use std::{
    env,
    future::Future,
    path::{Path, PathBuf},
    process::Command,
    str::FromStr,
};

use anyhow::{anyhow, bail};
use iroh::RelayUrl;
use tokio::fs;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use crate::service::linux::LinuxService;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use crate::service::macos::MacosService;

// Much of the windows module is invoked by the Windows Service Control Manager
// rather than our own code paths, so the compiler sees it as dead code.
#[cfg(target_os = "windows")]
#[allow(dead_code, reason = "invoked by the Windows Service Control Manager")]
mod windows;

#[cfg(target_os = "windows")]
pub(crate) use crate::service::windows::WindowsService;

#[derive(Debug, Clone)]
pub struct ServiceParams {
    pub ssh_port: u16,
    pub relay_url: Vec<String>,
    pub binary_path: PathBuf,
}

/// Discover the absolute path of the currently-running pigeons binary and
/// validate that it lives in a location suitable for a system daemon.
///
/// On Unix, the binary must be in a standard system path. On Windows, the
/// service installer copies the binary itself, so any path is accepted.
pub fn resolve_binary_path() -> anyhow::Result<PathBuf> {
    let exe = env::current_exe()?;
    let resolved = exe.canonicalize()?;

    #[cfg(unix)]
    {
        const SENSIBLE_PREFIXES: &[&str] = &[
            "/usr/local/bin",
            "/usr/bin",
            "/opt/homebrew/bin",
            "/opt/",
            "/usr/local/sbin",
            "/usr/sbin",
            "/var/usrlocal/bin/", // `/usr/local/bin` is a symlink to this in immutable Fedora distros.
        ];

        let path_str = resolved
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("binary path is not valid UTF-8: {resolved:?}"))?;
        // A line break would end the heredoc of an install script.
        if path_str.chars().any(char::is_control) {
            bail!("binary path contains control characters: {resolved:?}");
        }

        if !SENSIBLE_PREFIXES
            .iter()
            .any(|pfx| path_str.starts_with(pfx))
        {
            anyhow::bail!(
                "pigeons binary is at {path_str}, which doesn't look like a permanent install location.\n\
                 Install pigeons to one of the standard paths ({}) before running service install.",
                SENSIBLE_PREFIXES.join(", ")
            );
        }
    }

    tracing::info!("resolved pigeons binary path: {}", resolved.display());
    Ok(resolved)
}

pub trait Service {
    fn install(service_params: ServiceParams) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn info() -> impl Future<Output = anyhow::Result<()>> + Send;
    fn uninstall() -> impl Future<Output = anyhow::Result<()>> + Send;
    fn restart() -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// Checks that all relay URLs are valid and contain no control characters.
///
/// # Errors
///
/// Returns an error for the first URL that does not parse or contains a
/// control character (which `url::Url` strips during parsing).
pub fn validate_relay_urls(urls: &[String]) -> anyhow::Result<()> {
    for url in urls {
        if url.chars().any(char::is_control) {
            bail!("invalid relay URL '{url}': contains control characters");
        }
        RelayUrl::from_str(url).map_err(|err| anyhow!("invalid relay URL '{url}': {err}"))?;
    }
    Ok(())
}

/// Replaces each `[KEY]` placeholder in `template`, without searching inserted values.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn fill_template(template: &str, values: &[(&str, &str)]) -> String {
    let mut filled = String::with_capacity(template.len());
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('[') {
        filled.push_str(before);
        let replacement = values.iter().find_map(|(key, value)| {
            let after_key = after.strip_prefix(key)?.strip_prefix(']')?;
            Some((*value, after_key))
        });
        match replacement {
            Some((value, after_key)) => {
                filled.push_str(value);
                rest = after_key;
            }
            None => {
                filled.push('[');
                rest = after;
            }
        }
    }
    filled.push_str(rest);
    filled
}

/// Quotes and escapes an item for a systemd `ExecStart=` line.
///
/// Double quotes protect whitespace and punctuation; `\` and `"` are C-escaped
/// and `%` is doubled to suppress specifier expansion. When `escape_dollar` is
/// true (for arguments after the executable path), `$` is also doubled to
/// suppress environment variable substitution; systemd does not expand `$` in
/// the executable path itself.
#[cfg(any(target_os = "linux", test))]
fn systemd_quote(s: &str, escape_dollar: bool) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '%' => out.push_str("%%"),
            '$' if escape_dollar => out.push_str("$$"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Quotes and escapes the executable path (arg 0) for a systemd `ExecStart=` line.
#[cfg(any(target_os = "linux", test))]
fn systemd_quote_exec_path(path: &str) -> String {
    systemd_quote(path, false)
}

/// Formats relay URLs as `--relay-url` arguments for a systemd `ExecStart=` line.
#[cfg(any(target_os = "linux", test))]
fn systemd_relay_args(urls: &[String]) -> String {
    urls.iter()
        .map(|url| format!(" --relay-url {}", systemd_quote(url, true)))
        .collect()
}

/// Escapes text for an XML element body (such as a launchd plist `<string>`).
#[cfg(any(target_os = "macos", test))]
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// Formats relay URLs as `<string>` entries for a launchd plist `ProgramArguments` array.
#[cfg(any(target_os = "macos", test))]
fn macos_relay_args(urls: &[String]) -> String {
    urls.iter()
        .map(|url| {
            format!(
                "\n        <string>--relay-url</string>\n        <string>{}</string>",
                xml_escape(url)
            )
        })
        .collect()
}

pub async fn install(service_params: ServiceParams) -> anyhow::Result<()> {
    validate_relay_urls(&service_params.relay_url)?;
    tracing::info!(
        "installing service for os={}, ssh_port={}",
        env::consts::OS,
        service_params.ssh_port
    );
    match env::consts::OS {
        #[cfg(target_os = "linux")]
        "linux" => LinuxService::install(service_params).await,
        #[cfg(target_os = "macos")]
        "macos" => MacosService::install(service_params).await,
        #[cfg(target_os = "windows")]
        "windows" => WindowsService::install(service_params).await,
        _ => anyhow::bail!("service mode is only supported on linux, macos, and windows"),
    }
}

pub async fn uninstall() -> anyhow::Result<()> {
    match env::consts::OS {
        #[cfg(target_os = "linux")]
        "linux" => LinuxService::uninstall().await,
        #[cfg(target_os = "macos")]
        "macos" => MacosService::uninstall().await,
        #[cfg(target_os = "windows")]
        "windows" => WindowsService::uninstall().await,
        _ => anyhow::bail!("service mode is only supported on linux, macos, and windows"),
    }
}

pub async fn restart() -> anyhow::Result<()> {
    match env::consts::OS {
        #[cfg(target_os = "linux")]
        "linux" => LinuxService::restart().await,
        #[cfg(target_os = "macos")]
        "macos" => MacosService::restart().await,
        #[cfg(target_os = "windows")]
        "windows" => WindowsService::restart().await,
        _ => anyhow::bail!("service mode is only supported on linux, macos, and windows"),
    }
}

/// The run state of the pigeons service, as reported by the service manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceRunState {
    /// The service is running.
    Running,
    /// The service is installed but not running.
    NotRunning,
    /// The service manager does not know the service.
    NotInstalled,
    /// The service manager could not be asked, or its answer was not understood.
    Unknown,
}

/// Asks the platform's service manager whether the pigeons service is running.
pub fn service_run_state() -> ServiceRunState {
    let output = match env::consts::OS {
        "linux" => Command::new("systemctl")
            .args([
                "show",
                "--property=LoadState,ActiveState",
                "pigeons.service",
            ])
            .output(),
        "macos" => Command::new("launchctl")
            .args(["print", "system/computer.pigeons.daemon"])
            .output(),
        #[cfg(target_os = "windows")]
        "windows" => return WindowsService::run_state(),
        _ => return ServiceRunState::Unknown,
    };
    match output {
        Ok(output) => parse_run_state(
            env::consts::OS,
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        ),
        Err(err) => {
            tracing::debug!("failed to query the service manager: {err}");
            ServiceRunState::Unknown
        }
    }
}

/// Reads the run state from the output of the service manager query for `os`.
fn parse_run_state(os: &str, stdout: &str, stderr: &str) -> ServiceRunState {
    match os {
        "linux" => {
            // `systemctl show` prints one `Name=value` line per property.
            let property = |name: &str| {
                stdout
                    .lines()
                    .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            };
            match (property("LoadState"), property("ActiveState")) {
                (_, Some("active" | "reloading")) => ServiceRunState::Running,
                (Some("not-found"), _) => ServiceRunState::NotInstalled,
                (Some(_), Some(_)) => ServiceRunState::NotRunning,
                _ => ServiceRunState::Unknown,
            }
        }
        "macos" if stdout.contains("state = running") => ServiceRunState::Running,
        "macos" if stdout.contains("state = ") => ServiceRunState::NotRunning,
        "macos" if stderr.contains("Could not find service") => ServiceRunState::NotInstalled,
        _ => ServiceRunState::Unknown,
    }
}

/// Try to read the endpoint ID of the installed pigeons service.
/// The roost writes the endpoint ID string to /etc/pigeons/endpoint_id
/// on startup when running as root (service mode).
/// Returns Some(endpoint_id) if found, None otherwise.
pub async fn service_endpoint_id() -> Option<iroh::EndpointId> {
    let content = match env::consts::OS {
        "linux" => "/etc/pigeons/endpoint_id",
        "macos" => "/etc/pigeons/endpoint_id",
        "windows" => "C:\\ProgramData\\pigeons\\endpoint_id",
        _ => {
            tracing::warn!(
                "service-level endpoint id is only supported on linux, macos, and windows"
            );
            return None;
        }
    };
    let content = fs::read_to_string(content).await.ok()?;
    content.trim().parse().ok()
}

/// Print service logs to stdout.
pub fn service_log() -> anyhow::Result<()> {
    match env::consts::OS {
        "macos" => {
            let path = Path::new("/var/log/pigeons.log");
            if !path.exists() {
                anyhow::bail!(
                    "no log file found at /var/log/pigeons.log — is the service installed?"
                );
            }
            let status = Command::new("cat").arg(path).status()?;
            if !status.success() {
                anyhow::bail!("failed to read log file (try running with sudo)");
            }
            Ok(())
        }
        "linux" => {
            let status = Command::new("journalctl")
                .args(["-u", "pigeons.service", "--no-pager"])
                .status()?;
            if !status.success() {
                anyhow::bail!("failed to read service journal");
            }
            Ok(())
        }
        other => anyhow::bail!("service log is not supported on {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate(url: &str) -> anyhow::Result<()> {
        validate_relay_urls(&[url.to_string()])
    }

    #[test]
    fn parse_run_state_reads_systemctl() {
        let state = |load, active| {
            parse_run_state(
                "linux",
                &format!("LoadState={load}\nActiveState={active}\n"),
                "",
            )
        };

        assert_eq!(state("loaded", "active"), ServiceRunState::Running);
        assert_eq!(state("loaded", "inactive"), ServiceRunState::NotRunning);
        assert_eq!(state("loaded", "failed"), ServiceRunState::NotRunning);
        assert_eq!(
            state("not-found", "inactive"),
            ServiceRunState::NotInstalled
        );
        assert_eq!(
            parse_run_state("linux", "", "Failed to connect to bus"),
            ServiceRunState::Unknown
        );
    }

    #[test]
    fn parse_run_state_reads_launchctl() {
        let running = "system/computer.pigeons.daemon = {\n\tstate = running\n}";
        let stopped = "system/computer.pigeons.daemon = {\n\tstate = not running\n}";
        let missing = "Could not find service \"computer.pigeons.daemon\" in domain for system";

        assert_eq!(
            parse_run_state("macos", running, ""),
            ServiceRunState::Running
        );
        assert_eq!(
            parse_run_state("macos", stopped, ""),
            ServiceRunState::NotRunning
        );
        assert_eq!(
            parse_run_state("macos", "", missing),
            ServiceRunState::NotInstalled
        );
        assert_eq!(
            parse_run_state("macos", "", "permission denied"),
            ServiceRunState::Unknown
        );
    }

    #[test]
    fn validate_relay_urls_accepts_relay_urls() {
        validate("https://ee92s2vncvnx9k0vd.euc1.relay.iroh-svc.com/").unwrap();
        validate("https://relay.example.com:8443/path?x=1&y=2").unwrap();
        validate("https://relay.example.com/%41").unwrap();
    }

    #[test]
    fn validate_relay_urls_rejects_invalid_urls() {
        let err = validate("not a url").unwrap_err().to_string();

        assert!(err.contains("invalid relay URL"), "got: {err}");
    }

    #[test]
    fn validate_relay_urls_rejects_control_characters() {
        let err = validate("https://relay.example.com/\nUNIT_EOF")
            .unwrap_err()
            .to_string();

        assert!(err.contains("control characters"), "got: {err}");
    }

    #[test]
    fn systemd_relay_args_escapes_specifiers_env_and_quotes() {
        let urls = vec!["https://relay.example.com/%41?a=1&b=$HOME".to_string()];
        assert_eq!(
            systemd_relay_args(&urls),
            " --relay-url \"https://relay.example.com/%%41?a=1&b=$$HOME\""
        );
        assert_eq!(
            systemd_quote_exec_path(r#"/opt/my $dir "a"\pigeons%1"#),
            r#""/opt/my $dir \"a\"\\pigeons%%1""#
        );
    }

    #[test]
    fn fill_template_does_not_fill_inserted_values() {
        let template = "[BINARYPATH] roost --ssh-port [SSHPORT][RELAYARGS] [UNKNOWN]";
        let values = [
            ("BINARYPATH", "/opt/[RELAYARGS]/pigeons"),
            ("SSHPORT", "22"),
            (
                "RELAYARGS",
                " --relay-url https://relay.example.com/[SSHPORT]",
            ),
        ];

        assert_eq!(
            fill_template(template, &values),
            "/opt/[RELAYARGS]/pigeons roost --ssh-port 22 \
             --relay-url https://relay.example.com/[SSHPORT] [UNKNOWN]"
        );
    }

    #[test]
    fn macos_relay_args_escapes_xml() {
        let urls = vec!["https://relay.example.com/?a=1&b=2".to_string()];
        assert_eq!(
            macos_relay_args(&urls),
            "\n        <string>--relay-url</string>\n        <string>https://relay.example.com/?a=1&amp;b=2</string>"
        );
        assert_eq!(xml_escape("<a&b>"), "&lt;a&amp;b&gt;");
    }
}
