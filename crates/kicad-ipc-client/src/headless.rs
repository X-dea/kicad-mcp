//! Lifecycle management for private headless `kicad-cli api-server` processes
//! and cross-platform `kicad-cli` executable discovery.

#[cfg(any(windows, target_os = "macos", test))]
use std::env;
#[cfg(any(windows, test))]
use std::ffi::OsStr;
#[cfg(not(windows))]
use std::process::{Child, Command, Stdio};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use kicad_ipc_proto as proto;
use proto::kiapi::common::ApiStatusCode;
use tracing::{debug, warn};
#[cfg(windows)]
use windows_spawn::{Child, Command, CreationFlags, DropPolicy, SpawnOptions, Stdio};

use crate::{Client, Error, Result};

/// Owns a private `kicad-cli api-server` child process and its temporary
/// socket directory. Both are cleaned up on drop.
pub(crate) struct Headless {
    child: Child,
    directory: tempfile::TempDir,
    stderr_log: PathBuf,
}

impl Headless {
    pub(crate) fn start(cli: Option<&Path>) -> Result<Self> {
        let directory = tempfile::Builder::new().prefix("ki-").tempdir()?;
        let cli_path = cli.map(Path::to_owned).unwrap_or_else(default_cli_path);
        let socket_path = directory.path().join("api.sock");
        let stderr_log = directory.path().join("api-server.stderr.log");
        let stderr_file = File::create(&stderr_log)?;
        debug!(cli = %cli_path.display(), socket = %socket_path.display(), "starting headless kicad-cli api-server");

        let mut command = Command::new(&cli_path);
        command
            .arg("api-server")
            .arg("--socket")
            .arg(&socket_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));

        #[cfg(windows)]
        let child = spawn_in_private_job(&mut command)?;
        #[cfg(not(windows))]
        let child = command.spawn()?;
        Ok(Self {
            child,
            directory,
            stderr_log,
        })
    }

    pub(crate) fn connect(mut self, name: &str, timeout: Duration) -> Result<Client> {
        let socket_path = self.directory.path().join("api.sock");
        let socket_str = socket_path.to_str().ok_or_else(|| {
            Error::Configuration("temporary IPC socket path is not valid UTF-8".into())
        })?;
        let endpoint = format!("ipc://{socket_str}");
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return Err(Error::Configuration(
                "headless startup timeout overflow".into(),
            ));
        };

        loop {
            if let Some(status) = self.child.try_wait()? {
                let detail = self.read_stderr_tail();
                let suffix = if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                };
                return Err(Error::Startup(io::Error::other(format!(
                    "kicad-cli api-server exited prematurely with {status}{suffix}"
                ))));
            }
            // KiCad binds the socket before calling SetReadyToReply(true).
            // Only Ping is repeated during startup, before any caller command.
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining < Duration::from_millis(1) {
                let detail = self.read_stderr_tail();
                let msg = if detail.is_empty() {
                    "kicad-cli api-server did not become ready before timeout".to_owned()
                } else {
                    format!("kicad-cli api-server did not become ready before timeout: {detail}")
                };
                return Err(Error::Startup(io::Error::new(io::ErrorKind::TimedOut, msg)));
            }
            let probe_timeout = remaining.min(Duration::from_millis(250));
            let probe = Client::connect(&endpoint, name, "", probe_timeout).and_then(|mut c| {
                c.ping()?;
                Ok(c)
            });
            match probe {
                Ok(client) => {
                    debug!(endpoint = %endpoint, "headless kicad-cli api-server is ready");
                    return client.with_server(self, timeout);
                }
                Err(
                    Error::Connect(_)
                    | Error::Transport(nng::Error::TimedOut | nng::Error::ConnectionReset)
                    | Error::Api {
                        code: ApiStatusCode::AsNotReady | ApiStatusCode::AsBusy,
                        ..
                    },
                ) => {
                    let sleep_for = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(40));
                    thread::sleep(sleep_for);
                }
                Err(err) => return Err(err),
            }
        }
    }

    pub(crate) fn exited_status(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                let detail = self.read_stderr_tail();
                if detail.is_empty() {
                    Some(format!("exited with {status}"))
                } else {
                    Some(format!("exited with {status}: {detail}"))
                }
            }
            Ok(None) => None,
            Err(err) => Some(format!("status check failed: {err}")),
        }
    }

    fn read_stderr_tail(&self) -> String {
        let Ok(raw) = fs::read_to_string(&self.stderr_log) else {
            return String::new();
        };
        let trimmed = raw.trim();
        let tail: Vec<&str> = trimmed.lines().rev().take(8).collect();
        tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
    }
}

impl Drop for Headless {
    fn drop(&mut self) {
        match self.child.kill() {
            Ok(()) => {
                let _ = self.child.wait();
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
                let _ = self.child.wait();
            }
            Err(err) => {
                warn!(error = %err, "failed to kill headless kicad-cli api-server on drop");
            }
        }
    }
}

/// Discovers the default `kicad-cli` executable path for the current platform.
///
/// On Windows, searches `Program Files\KiCad`, `%LOCALAPPDATA%\Programs\KiCad`,
/// and `Program Files (x86)\KiCad` for KiCad 11+ installations (preferring
/// higher versions, stable releases over prereleases of the same numeric
/// version, and standard 64-bit install roots). When no KiCad 11+ installation
/// is found there, checks `PATH` for `kicad-cli.exe` before falling back to an
/// older standard installation or bare `kicad-cli`.
///
/// On macOS, checks standard `.app` bundle paths and Homebrew locations
/// (`/opt/homebrew/bin` and `/usr/local/bin`) before falling back to
/// `kicad-cli` on `PATH`.
///
/// On other platforms (such as Linux), resolves `kicad-cli` via `PATH`.
pub fn default_cli_path() -> PathBuf {
    #[cfg(windows)]
    {
        let mut roots: Vec<(u8, PathBuf)> = Vec::new();
        if let Some(pf) = env::var_os("ProgramFiles") {
            roots.push((2, PathBuf::from(pf).join("KiCad")));
        }
        if let Some(local) = env::var_os("LOCALAPPDATA") {
            roots.push((1, PathBuf::from(local).join("Programs").join("KiCad")));
        }
        if let Some(pf86) = env::var_os("ProgramFiles(x86)") {
            roots.push((0, PathBuf::from(pf86).join("KiCad")));
        }
        discover_windows_cli(&roots, env::var_os("PATH").as_deref())
    }
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "macos")]
        {
            let mut candidates = vec![PathBuf::from(
                "/Applications/KiCad/KiCad.app/Contents/MacOS/kicad-cli",
            )];
            if let Some(home) = env::var_os("HOME") {
                let home = PathBuf::from(home);
                candidates.push(home.join("Applications/KiCad/KiCad.app/Contents/MacOS/kicad-cli"));
                candidates.push(PathBuf::from(
                    "/Applications/KiCad.app/Contents/MacOS/kicad-cli",
                ));
                candidates.push(home.join("Applications/KiCad.app/Contents/MacOS/kicad-cli"));
            } else {
                candidates.push(PathBuf::from(
                    "/Applications/KiCad.app/Contents/MacOS/kicad-cli",
                ));
            }
            candidates.push(PathBuf::from("/opt/homebrew/bin/kicad-cli"));
            candidates.push(PathBuf::from("/usr/local/bin/kicad-cli"));
            for cli in candidates {
                if cli.is_file() {
                    return cli;
                }
            }
        }
        PathBuf::from("kicad-cli")
    }
}

#[cfg(any(windows, test))]
const MIN_SUPPORTED_MAJOR: u32 = 11;

#[cfg(any(windows, test))]
fn discover_windows_cli(roots: &[(u8, PathBuf)], path_var: Option<&OsStr>) -> PathBuf {
    let mut candidates = Vec::new();
    for (priority, root) in roots {
        let Ok(versions) = fs::read_dir(root) else {
            continue;
        };
        for dir in versions.flatten() {
            let name = dir.file_name();
            let Some((version, is_stable, prerelease)) = parse_version_dir(&name.to_string_lossy())
            else {
                continue;
            };
            let cli = dir.path().join("bin").join("kicad-cli.exe");
            if cli.is_file() {
                candidates.push((version, is_stable, prerelease, *priority, cli));
            }
        }
    }
    if let Some((_, _, _, _, cli)) = candidates
        .iter()
        .filter(|(version, ..)| version.first().copied().unwrap_or(0) >= MIN_SUPPORTED_MAJOR)
        .max()
    {
        return cli.clone();
    }
    if let Some(cli) = path_var.and_then(|raw| find_executable_in_path(raw, "kicad-cli.exe")) {
        return cli;
    }
    if let Some((_, _, _, _, cli)) = candidates.into_iter().max() {
        return cli;
    }
    PathBuf::from("kicad-cli")
}

#[cfg(any(windows, test))]
fn find_executable_in_path(path_var: &OsStr, executable: &str) -> Option<PathBuf> {
    env::split_paths(path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(executable))
        .find(|candidate| candidate.is_file())
}

#[cfg(windows)]
fn spawn_in_private_job(command: &mut Command) -> io::Result<Child> {
    // Assign the job at process creation so even a hard kill during startup
    // closes its last handle and terminates this server and its descendants.
    command.spawn_with(
        SpawnOptions::new()
            .creation_flags(CreationFlags::NO_WINDOW)
            .drop_policy(DropPolicy::KillTree),
    )
}

#[cfg(any(windows, test))]
fn parse_version_dir(name: &str) -> Option<(Vec<u32>, bool, String)> {
    let (prefix, suffix) = match name.split_once(['-', '_']) {
        Some((head, tail)) => (head, Some(tail)),
        None => (name, None),
    };
    let version = prefix
        .split('.')
        .map(str::parse::<u32>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;
    if version.is_empty() {
        return None;
    }
    let is_stable = suffix.is_none();
    let prerelease = suffix.unwrap_or("").to_ascii_lowercase();
    Some((version, is_stable, prerelease))
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::{os::windows::fs::OpenOptionsExt, process};

    use super::*;

    fn create_fake_cli(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fake cli parent");
        }
        File::create(path).expect("create fake cli binary");
    }

    #[test]
    fn windows_cli_discovery_prefers_stable_over_prerelease_and_higher_versions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pf = dir.path().join("ProgramFiles").join("KiCad");
        let local = dir
            .path()
            .join("LocalAppData")
            .join("Programs")
            .join("KiCad");

        let rc1 = pf.join("11.0-rc1").join("bin").join("kicad-cli.exe");
        let rc2 = local.join("11.0-rc2").join("bin").join("kicad-cli.exe");
        let stable_local = local.join("11.0").join("bin").join("kicad-cli.exe");
        let stable_pf = pf.join("11.0").join("bin").join("kicad-cli.exe");
        let older = pf.join("10.0").join("bin").join("kicad-cli.exe");

        create_fake_cli(&older);
        create_fake_cli(&rc1);
        let roots = vec![(2, pf.clone()), (1, local.clone())];
        assert_eq!(discover_windows_cli(&roots, None), rc1);

        create_fake_cli(&rc2);
        assert_eq!(discover_windows_cli(&roots, None), rc2);

        create_fake_cli(&stable_local);
        assert_eq!(discover_windows_cli(&roots, None), stable_local);

        create_fake_cli(&stable_pf);
        assert_eq!(discover_windows_cli(&roots, None), stable_pf);
    }

    #[test]
    fn windows_cli_discovery_checks_path_before_unsupported_standard_installs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pf = dir.path().join("ProgramFiles").join("KiCad");
        let custom_bin = dir.path().join("custom").join("bin");

        let kicad_10 = pf.join("10.0").join("bin").join("kicad-cli.exe");
        let path_cli = custom_bin.join("kicad-cli.exe");
        create_fake_cli(&kicad_10);
        create_fake_cli(&path_cli);

        let roots = vec![(2, pf)];
        let path_env = env::join_paths([&custom_bin]).expect("join PATH");
        assert_eq!(discover_windows_cli(&roots, Some(&path_env)), path_cli);

        // Without PATH, fall back to the legacy install so the version check
        // reports a clear unsupported-version error instead of file-not-found.
        assert_eq!(discover_windows_cli(&roots, None), kicad_10);
        assert_eq!(discover_windows_cli(&[], None), PathBuf::from("kicad-cli"));
    }

    #[cfg(windows)]
    #[test]
    fn the_private_server_exits_when_its_owner_skips_drop() -> io::Result<()> {
        const LOG_PATH: &str = "KICAD_IPC_TEST_OWNER_LOG";
        const SPAWNED: i32 = 42;
        if let Some(path) = env::var_os(LOG_PATH) {
            let log = File::options()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(path)?;
            let mut command = Command::new("cmd.exe");
            command
                .args(["/d", "/q"])
                .stdin(Stdio::inherit())
                .stdout(Stdio::null())
                .stderr(Stdio::from(log));
            let _server = spawn_in_private_job(&mut command)?;
            process::exit(SPAWNED);
        }

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("server.log");
        let mut owner = process::Command::new(env::current_exe()?)
            .args([
                "--exact",
                "headless::tests::the_private_server_exits_when_its_owner_skips_drop",
            ])
            .env(LOG_PATH, &path)
            .stdin(process::Stdio::piped())
            .stdout(process::Stdio::null())
            .spawn()?;
        // An orphaned shell would keep reading this pipe and holding the log
        // exclusively open. Closing the writer also releases it on test
        // failure.
        let _input = owner.stdin.take().expect("piped owner stdin");
        assert_eq!(owner.wait()?.code(), Some(SPAWNED));
        let start = Instant::now();
        while let Err(err) = File::open(&path) {
            if start.elapsed() >= Duration::from_secs(5) {
                return Err(err);
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }
}
