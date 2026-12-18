use std::process::{Command, Stdio};

use tempfile::TempPath;

use crate::{
    Service, ServiceParams,
    service::{systemd_quote_exec_path, systemd_relay_args},
};

#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub(crate) struct LinuxService;

#[cfg(target_os = "linux")]
impl Service for LinuxService {
    async fn install(service_params: ServiceParams) -> anyhow::Result<()> {
        let path = Self::init_install_script(service_params)?;
        tracing::debug!("running install script: {}", path.display());

        let status = Command::new("sh")
            .arg(&path)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()?;

        if !status.success() {
            anyhow::bail!("install script failed with exit code: {}", status);
        }

        Ok(())
    }

    async fn info() -> anyhow::Result<()> {
        anyhow::bail!("service info is not yet supported")
    }

    async fn uninstall() -> anyhow::Result<()> {
        let path = Self::init_uninstall_script()?;
        tracing::debug!("running uninstall script: {}", path.display());

        let status = Command::new("sh")
            .arg(&path)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()?;

        if !status.success() {
            anyhow::bail!("uninstall script failed with exit code: {}", status);
        }

        Ok(())
    }

    async fn restart() -> anyhow::Result<()> {
        let status = Command::new("systemctl")
            .args(["restart", "pigeons.service"])
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()?;

        if !status.success() {
            anyhow::bail!("systemctl restart failed with exit code: {}", status);
        }

        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl LinuxService {
    const INSTALL_SH_BYTES: &str = include_str!("../../service/install_linux.sh");
    const UNINSTALL_SH_BYTES: &str = include_str!("../../service/uninstall_linux.sh");

    fn init_install_script(service_params: ServiceParams) -> anyhow::Result<TempPath> {
        use std::io::Write as _;

        let relay_args = systemd_relay_args(&service_params.relay_url);
        let binary_path = service_params
            .binary_path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("binary path is not valid UTF-8"))?;

        let mut temp_sh = tempfile::Builder::new()
            .prefix("pigeons_install-")
            .suffix(".sh")
            .tempfile_in("/tmp")?;
        // Replace `[RELAYARGS]` last so relay URLs containing other placeholders
        // are not substituted.
        let script = Self::INSTALL_SH_BYTES
            .replace("[SSHPORT]", &service_params.ssh_port.to_string())
            .replace("[BINARYPATH]", &systemd_quote_exec_path(binary_path))
            .replace("[RELAYARGS]", &relay_args);
        temp_sh.write_all(script.as_bytes())?;
        // The file is deleted when the returned path is dropped, after the
        // script has run.
        Ok(temp_sh.into_temp_path())
    }

    fn init_uninstall_script() -> anyhow::Result<TempPath> {
        use std::io::Write as _;

        let mut temp_sh = tempfile::Builder::new()
            .prefix("pigeons_uninstall-")
            .suffix(".sh")
            .tempfile_in("/tmp")?;
        temp_sh.write_all(Self::UNINSTALL_SH_BYTES.as_bytes())?;
        // The file is deleted when the returned path is dropped, after the
        // script has run.
        Ok(temp_sh.into_temp_path())
    }
}
