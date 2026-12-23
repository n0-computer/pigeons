//! The roost as a service, installed and run with n0-daemon.

#[cfg(windows)]
use std::{env, process::Command};
use std::{fs as std_fs, io, path::Path};
#[cfg(unix)]
use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};

use anyhow::Context as _;
use iroh::EndpointId;
use iroh_pigeons::NAME;
#[cfg(target_os = "macos")]
use iroh_pigeons::{CONFIG_FILE, Config};
#[cfg(windows)]
use n0_daemon::Action;
use n0_daemon::{Daemon, DaemonCtx, Dirs, Plan, Scope};
use tokio::fs;

/// The file in the service's data directory holding the roost's endpoint ID.
const ENDPOINT_ID_FILE: &str = "endpoint_id";

/// The directory the service of pigeons 0.2 and older kept its files in, beside its config.
#[cfg(unix)]
const LEGACY_DIR: &str = "/etc/pigeons";

/// Returns the roost service, running `pigeons roost` followed by `args`.
pub(crate) fn roost_service(args: impl IntoIterator<Item = String>) -> Daemon {
    Daemon::new(NAME)
        .identifier("computer.pigeons.daemon")
        .description(env!("CARGO_PKG_DESCRIPTION"))
        .version(env!("CARGO_PKG_VERSION"))
        .start_record(true)
        .env("RUST_LOG", "info")
        .default_scope(Scope::System)
        .start_after("sshd")
        .windows_firewall(true)
        // Every service pigeons 0.2 and older installed passes --ssh-port. Remove
        // the marker a few releases after the switch to n0-daemon.
        .legacy_marker("--ssh-port")
        .arg("roost")
        .args(args)
}

/// Records `id` for `pigeons service status`, when this process runs as the service.
///
/// The file is world-readable, so a user without rights on the service can read it.
pub(crate) async fn publish_endpoint_id(ctx: &DaemonCtx, id: EndpointId) -> anyhow::Result<()> {
    let Some(dirs) = ctx.dirs() else {
        return Ok(());
    };
    let path = dirs.data.join(ENDPOINT_ID_FILE);
    fs::write(&path, id.to_string())
        .await
        .with_context(|| format!("cannot write {}", path.display()))?;
    #[cfg(unix)]
    fs::set_permissions(&path, Permissions::from_mode(0o644)).await?;
    Ok(())
}

/// Returns the endpoint ID the service with directories `dirs` recorded, if it ran.
pub(crate) fn service_endpoint_id(dirs: &Dirs) -> Option<EndpointId> {
    let path = dirs.data.join(ENDPOINT_ID_FILE);
    std_fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Removes the endpoint ID file the service of pigeons 0.2 and older left next to its config.
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn remove_legacy_files(_plan: &Plan) {
    // Remove this a few releases after the switch to n0-daemon.
    remove_legacy_file(&Path::new(LEGACY_DIR).join(ENDPOINT_ID_FILE));
}

/// Moves the machine-wide config of pigeons 0.2 and older to where this version reads it.
///
/// pigeons 0.2 kept it in `/etc/pigeons` on macOS too.
#[cfg(target_os = "macos")]
pub(crate) fn move_legacy_config() {
    // Remove this a few releases after the switch to n0-daemon.
    let old = Path::new(LEGACY_DIR).join(CONFIG_FILE);
    if old.exists()
        && let Ok(new) = Config::system_config_path()
        && !new.exists()
    {
        let moved = new
            .parent()
            .map_or(Ok(()), std_fs::create_dir_all)
            .and_then(|()| std_fs::rename(&old, &new));
        match moved {
            Ok(()) => println!("Moved {} to {}.", old.display(), new.display()),
            Err(err) => tracing::warn!("cannot move {}: {err}", old.display()),
        }
    }
}

/// Removes the endpoint ID file the service of pigeons 0.2 and older left, and its directory.
#[cfg(target_os = "macos")]
pub(crate) fn remove_legacy_files(_plan: &Plan) {
    // Remove this a few releases after the switch to n0-daemon.
    let legacy = Path::new(LEGACY_DIR);
    remove_legacy_file(&legacy.join(ENDPOINT_ID_FILE));
    // The directory is left alone if anything else is in it.
    std_fs::remove_dir(legacy).ok();
}

/// Removes the binary and firewall rules the service of pigeons 0.2 and older left.
///
/// The old service ran a copy in the data directory, and its firewall rules
/// allow the copy.
#[cfg(windows)]
pub(crate) fn remove_legacy_files(plan: &Plan) {
    // Remove this a few releases after the switch to n0-daemon.
    let binary = plan.paths().dirs.data.join("pigeons.exe");
    let had_binary = binary.exists();
    remove_legacy_file(&binary);
    // A purge removes the old binary with the data directory, before this runs.
    let is_uninstall = plan.action() == Action::Uninstall;
    let Some(root) = env::var_os("SystemRoot").filter(|_| had_binary || is_uninstall) else {
        return;
    };
    let rules = "'pigeons Service Outbound','pigeons Service Inbound','pigeons Service HTTPS'";
    let script =
        format!("Remove-NetFirewallRule -DisplayName {rules} -ErrorAction SilentlyContinue");
    let powershell = Path::new(&root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let removed = Command::new(powershell)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output();
    if let Err(err) = removed {
        tracing::warn!("cannot remove the firewall rules of pigeons 0.2: {err}");
    }
}

/// Removes a file of pigeons 0.2 and older, if it is there.
fn remove_legacy_file(path: &Path) {
    match std_fs::remove_file(path) {
        Ok(()) => println!("Removed {}, which pigeons 0.2 left.", path.display()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!("cannot remove {}: {err}", path.display()),
    }
}
