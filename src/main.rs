mod service;

use std::{
    io::{self, IsTerminal},
    process,
    str::FromStr,
};

use clap::{ArgAction, Args, Parser, Subcommand};
use iroh::{EndpointId, RelayUrl};
use iroh_pigeons::{
    Config, NAME, RoostConfig, Tunnel, add_tunnel_host, home_ssh_dir, list_tunnel_hosts,
    publish_telemetry_choice_for_service, remove_tunnel_host,
};
use n0_daemon::{Action, DaemonCommand, DaemonCtx, Hooks, Plan, Scope, Status};
use tokio::{
    io::{self as async_io, AsyncBufRead, AsyncBufReadExt, BufReader},
    runtime::Handle,
    signal, task,
};

use crate::service::{
    publish_endpoint_id, remove_legacy_files, roost_service, service_endpoint_id,
};

const RELAY_URL_HELP: &str = "use this relay server, replacing the defaults (repeatable)";

/// Kept to what the iroh-services client actually reports: endpoint counters.
const TELEMETRY_PITCH: &str = "\
pigeons can send anonymous metrics to help us develop iroh, the peer-to-peer
network it flies over. They are counts of: relay usage,
hole-punching success, bytes moved. No hostnames, no usernames, no SSH
traffic, and nothing about the machines you connect to.";

/// Derive a route name from an endpoint ID for when `--name` is omitted.
///
/// Truncation counts characters rather than bytes: the ID is unvalidated user
/// input at this point, and slicing it by byte index panics whenever the cut
/// lands inside a multi-byte character.
fn default_route_name(id: &str) -> String {
    let prefix: String = id.chars().take(8).collect();
    format!("pigeon-{prefix}")
}

#[derive(Parser, Debug)]
#[command(
    name = NAME,
    about = "carrier pigeons for your SSH connections. no IP addresses, no problem."
)]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Set up a roost. Accepts incoming pigeons and delivers them to your local sshd
    Roost(RoostArgs),
    /// Send a pigeon to a remote roost, opening a local tunnel for SSH
    Fly(FlyArgs),
    /// Train a pigeon route (add an SSH config entry for a remote roost)
    Add(AddArgs),
    /// See what pigeon routes are configured
    List,
    /// Forget a pigeon route (remove an SSH config entry)
    Remove(RemoveArgs),
    /// Coop management: install or uninstall pigeons as a service
    Service {
        #[command(subcommand)]
        op: DaemonCommand<ServiceInstallArgs>,
    },
    /// Print the version number
    Version,
    /// Print the paths used for config and other files
    Paths,
}

#[derive(Args, Clone, Debug)]
pub struct ServiceInstallArgs {
    /// Which port your local sshd is nesting on
    #[arg(long, default_value = "22")]
    pub ssh_port: u16,

    #[arg(long, value_name = "URL", help = RELAY_URL_HELP, action = ArgAction::Append)]
    pub relay_url: Vec<RelayUrl>,
}

impl ServiceInstallArgs {
    /// Returns the arguments the service passes to `pigeons roost`.
    fn roost_args(&self) -> Vec<String> {
        let relay_args = self
            .relay_url
            .iter()
            .flat_map(|url| ["--relay-url".to_string(), url.to_string()]);
        ["--ssh-port".to_string(), self.ssh_port.to_string()]
            .into_iter()
            .chain(relay_args)
            .collect()
    }
}

#[derive(Args, Clone, Debug)]
pub struct RoostArgs {
    /// Which port your local sshd is nesting on
    #[arg(long, default_value = "22")]
    pub ssh_port: u16,

    /// Use a throwaway identity instead of persisting keys
    #[arg(short, long, default_value_t = false)]
    pub ephemeral: bool,

    #[arg(long, value_name = "URL", help = RELAY_URL_HELP, action = ArgAction::Append)]
    pub relay_url: Vec<RelayUrl>,
}

#[derive(Args, Clone, Debug)]
pub struct FlyArgs {
    /// The public key of the remote roost to fly to
    #[arg()]
    pub public_key: String,

    /// Bridge stdin/stdout instead of binding a local port (for use as SSH ProxyCommand)
    #[arg(long, default_value_t = false)]
    pub stdio: bool,

    #[arg(long, value_name = "URL", help = RELAY_URL_HELP, action = ArgAction::Append)]
    pub relay_url: Vec<String>,
}

#[derive(Args, Clone, Debug)]
pub struct AddArgs {
    /// The endpoint ID of the remote roost
    #[arg(long)]
    pub id: String,

    /// A friendly name for this pigeon route (used as SSH Host name)
    #[arg(long)]
    pub name: Option<String>,
}

#[derive(Args, Clone, Debug)]
pub struct RemoveArgs {
    /// The name of the pigeon route to remove
    #[arg()]
    pub name: String,
}

/// Whether this invocation is one we can interrupt with the telemetry question.
/// Only a person setting pigeons up at a terminal should ever see it.
fn should_ask_about_telemetry(cmd: &Cmd) -> bool {
    let setup_command = match cmd {
        // `fly --stdio` is ssh's ProxyCommand: a prompt would corrupt the tunnel.
        Cmd::Fly(args) => !args.stdio,
        Cmd::Roost(_) | Cmd::Add(_) => true,
        // `service install --manual` only prints commands.
        Cmd::Service {
            op: op @ DaemonCommand::Install { .. },
        } => !op.is_read_only(),
        _ => false,
    };

    // An elevated run would write the answer into root's config, and the
    // unelevated half of `service install` has already asked by then.
    setup_command
        && !n0_daemon::is_elevated()
        && io::stdin().is_terminal()
        && io::stderr().is_terminal()
}

/// Reads a yes or no answer from `input`, re-asking until it gets one. An empty
/// line takes `default`; end of input returns `None`, which is not a no.
async fn read_yes_no<R: AsyncBufRead + Unpin>(
    input: &mut R,
    default: bool,
) -> io::Result<Option<bool>> {
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line).await? == 0 {
            return Ok(None);
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(Some(default)),
            "y" | "yes" => return Ok(Some(true)),
            "n" | "no" => return Ok(Some(false)),
            _ => eprint!("please answer 'y' or 'n': "),
        }
    }
}

/// Asks about telemetry the first time someone sets pigeons up. Both answers
/// are recorded, which is what makes it a one-time question. Failures are
/// swallowed: a preference we cannot record must not stop the command itself.
async fn ask_about_telemetry_once() {
    let Ok(config_path) = Config::config_path() else {
        return;
    };
    // Deliberately not `load_or_default`: a config we could not parse is one we
    // must not overwrite.
    let Ok(mut config) = Config::load_user().await else {
        return;
    };
    if config.telemetry_enabled.is_some() {
        return;
    }

    eprintln!("\n{TELEMETRY_PITCH}\n");
    eprint!("Send anonymous metrics? [y/N] ");
    let enabled = match read_yes_no(&mut BufReader::new(async_io::stdin()), false).await {
        Ok(Some(enabled)) => enabled,
        // No answer: leave the config alone so the next run asks again.
        Ok(None) => {
            eprintln!();
            return;
        }
        Err(err) => {
            tracing::warn!("failed reading telemetry answer: {err:#}");
            return;
        }
    };

    config.telemetry_enabled = Some(enabled);
    if let Err(err) = config.store().await {
        eprintln!("could not save your answer: {err:#}\n");
        return;
    }
    let path = config_path.display();
    if enabled {
        eprintln!("\nThanks! Set telemetry_enabled = false in {path} to turn metrics off.\n");
    } else {
        eprintln!("\nNo metrics will be sent. Set telemetry_enabled = true in {path} to opt in.\n");
    }
}

/// Carries the installing user's telemetry choice over to the service, which
/// reads root's config rather than theirs. A failure here leaves the service
/// opted out, which is not worth failing a successful install over.
async fn report_service_telemetry() {
    let enabled = match publish_telemetry_choice_for_service().await {
        Ok(enabled) => enabled,
        Err(err) => {
            println!("Could not record a telemetry setting for the service: {err:#}");
            false
        }
    };

    let path = Config::system_config_path()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "the machine-wide config".to_string());
    if enabled {
        println!(
            "Anonymous metrics: on for the service. Set telemetry_enabled = false in {path} to turn them off."
        );
    } else {
        println!(
            "Anonymous metrics: off for the service. Set telemetry_enabled = true in {path} to opt in."
        );
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(io::stderr)
        .init();

    let cli = Cli::parse();
    let should_ask = should_ask_about_telemetry(&cli.cmd);
    // A roost asks once it knows it is not the service. At sign-in, Windows starts
    // a user service in a console window, with no sign that it is the service.
    if should_ask && !matches!(cli.cmd, Cmd::Roost(_)) {
        ask_about_telemetry_once().await;
    }

    match cli.cmd {
        Cmd::Roost(args) => {
            roost_service([])
                .serve(move |ctx| run_roost(args, ctx, should_ask))
                .await
        }
        Cmd::Fly(args) => {
            let mut builder = Tunnel::builder_ephemeral().await?;
            for url in &args.relay_url {
                builder.relay_urls.push(
                    RelayUrl::from_str(url)
                        .map_err(|e| anyhow::anyhow!("invalid relay URL '{url}': {e}"))?,
                );
            }
            let tunnel = builder.build().await?;
            tunnel
                .clone()
                .close_after(async move {
                    let remote_id = EndpointId::from_str(&args.public_key)?;

                    if args.stdio {
                        tunnel.fly_stdio(remote_id).await?;
                    } else {
                        let fut = tunnel.fly(remote_id);
                        tokio::select! {
                            res = fut => {
                                if let Err(err) = res {
                                    eprintln!("error: {err}");
                                };
                            }
                            _ = signal::ctrl_c() => {
                                println!("shutting down...");
                            }
                        };
                    }

                    Ok(())
                })
                .await
        }
        Cmd::Add(args) => {
            let name = args.name.unwrap_or_else(|| default_route_name(&args.id));
            let name = name.trim();
            if name.is_empty() {
                anyhow::bail!("host name cannot be empty");
            }
            if name.chars().any(|c| c.is_whitespace()) {
                anyhow::bail!("host name '{name}' cannot contain whitespace");
            }
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
            {
                anyhow::bail!(
                    "host name '{name}' contains invalid characters (use letters, digits, hyphens, dots, or underscores)"
                );
            }
            let endpoint_id = EndpointId::from_str(&args.id)?;
            add_tunnel_host(name, &endpoint_id).await?;

            println!("Pigeon route '{name}' added to ~/.ssh/config");
            println!();
            println!("  Fly with: ssh <user>@{name}");
            Ok(())
        }
        Cmd::List => {
            let entries = list_tunnel_hosts().await?;
            if entries.is_empty() {
                println!("No pigeon routes configured.");
            } else {
                println!("Pigeon routes:");
                println!();
                for entry in &entries {
                    println!("  {:<20} {}", entry.name, entry.endpoint_id);
                }
            }
            Ok(())
        }
        Cmd::Remove(args) => {
            remove_tunnel_host(&args.name).await?;
            println!("Pigeon route '{}' removed.", args.name);
            Ok(())
        }
        Cmd::Version => {
            println!("pigeons v{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Cmd::Paths => {
            println!("config: {:?}", Config::config_path()?);
            if let Ok(system_config) = Config::system_config_path() {
                println!("system config: {system_config:?}");
            }
            let ssh_dir = home_ssh_dir()?;
            let pub_key = ssh_dir.join("pigeons_ed25519.pub");
            let priv_key = ssh_dir.join("pigeons_ed25519");
            println!("ssh public key: {pub_key:?}");
            println!("ssh private key: {priv_key:?}");
            Ok(())
        }
        Cmd::Service { op } => run_service_command(op).await,
    }
}

/// Runs a roost until the daemon should stop, as the service or in the foreground.
async fn run_roost(args: RoostArgs, ctx: DaemonCtx, should_ask: bool) -> anyhow::Result<()> {
    if should_ask && ctx.dirs().is_none() {
        ask_about_telemetry_once().await;
    }
    let RoostArgs {
        ssh_port,
        ephemeral,
        relay_url,
    } = args;
    let mut builder = if ephemeral {
        Tunnel::builder_ephemeral().await?
    } else {
        Tunnel::builder_from_ssh_dir(home_ssh_dir()?).await?
    };
    builder.roost = Some(RoostConfig { ssh_port });
    builder.relay_urls.extend(relay_url);
    let tunnel = builder.build().await?;
    tunnel
        .clone()
        .close_after(async move {
            let id = tunnel.endpoint().id();
            // An ephemeral roost is never the service, and publishing its
            // throwaway ID would replace the service's.
            if !ephemeral && let Err(err) = publish_endpoint_id(&ctx, id).await {
                tracing::warn!("cannot publish the endpoint ID: {err:#}");
            }
            println!("roost is running! id: {id}");
            ctx.shutdown().cancelled().await;
            Ok(())
        })
        .await
}

/// Runs a service command for the roost service.
async fn run_service_command(op: DaemonCommand<ServiceInstallArgs>) -> anyhow::Result<()> {
    let roost_args = op
        .install_args()
        .map(ServiceInstallArgs::roost_args)
        .unwrap_or_default();
    let service = roost_service(roost_args);
    let hooks = RoostHooks {
        runtime: Handle::current(),
    };
    // Calls to the service manager block, so the command runs on a blocking thread.
    let outcome = task::spawn_blocking(move || op.run_with(&service, &hooks)).await??;
    if outcome.exit_code() != 0 {
        process::exit(outcome.exit_code());
    }
    Ok(())
}

/// The hooks of the roost service.
///
/// They add the roost ID to the status, and carry the telemetry choice over to
/// a system install. For a manual system install, they name the config file
/// for the choice. They also remove what the service of pigeons 0.2 left.
struct RoostHooks {
    runtime: Handle,
}

impl Hooks for RoostHooks {
    fn status_lines(&self, status: &Status) -> Vec<(String, String)> {
        let dirs = status.paths.as_ref().map(|paths| &paths.dirs);
        match dirs.and_then(service_endpoint_id) {
            Some(id) => vec![
                ("Roost ID".into(), id.to_string()),
                (
                    "Connect".into(),
                    format!("pigeons add --id {id} --name my-roost"),
                ),
            ],
            None => vec![("Roost ID".into(), "not published yet".into())],
        }
    }

    // The commands of a manual install cannot carry the telemetry choice over.
    fn plan_notes(&self, plan: &Plan) -> Vec<String> {
        if !plan.is_manual_install() || plan.scope() != Scope::System {
            return Vec::new();
        }
        let Ok(path) = Config::system_config_path() else {
            return Vec::new();
        };
        vec![format!(
            "The service reads its telemetry choice from {}. To turn anonymous metrics on, \
             add the line telemetry_enabled = true there.",
            path.display()
        )]
    }

    // The new service reads its config once, at start.
    fn before_apply(&self, plan: &Plan) {
        if plan.scope() != Scope::System || plan.action() == Action::Uninstall {
            return;
        }
        #[cfg(target_os = "macos")]
        service::move_legacy_config();
        self.runtime.block_on(report_service_telemetry());
    }

    fn after_apply(&self, plan: &Plan) {
        if plan.scope() == Scope::System {
            remove_legacy_files(plan);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_route_name_uses_id_prefix() {
        assert_eq!(
            default_route_name("bb8e1a5661a6dfa9ae2dd978922f30f5"),
            "pigeon-bb8e1a56"
        );
    }

    #[test]
    fn default_route_name_handles_short_ids() {
        assert_eq!(default_route_name("abc"), "pigeon-abc");
        assert_eq!(default_route_name(""), "pigeon-");
    }

    async fn answer(input: &str, default: bool) -> Option<bool> {
        read_yes_no(&mut BufReader::new(input.as_bytes()), default)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn read_yes_no_accepts_both_spellings_in_any_case() {
        assert_eq!(answer("y\n", false).await, Some(true));
        assert_eq!(answer("YES\n", false).await, Some(true));
        assert_eq!(answer("  n  \n", true).await, Some(false));
        assert_eq!(answer("No\n", true).await, Some(false));
    }

    #[tokio::test]
    async fn read_yes_no_takes_the_default_on_a_bare_newline() {
        assert_eq!(answer("\n", true).await, Some(true));
        assert_eq!(answer("\n", false).await, Some(false));
    }

    #[tokio::test]
    async fn read_yes_no_reprompts_until_the_answer_parses() {
        assert_eq!(answer("maybe\nsure\nn\n", true).await, Some(false));
    }

    #[tokio::test]
    async fn read_yes_no_returns_none_at_end_of_input() {
        assert_eq!(answer("", true).await, None);
        assert_eq!(answer("maybe\n", true).await, None);
    }

    #[test]
    fn telemetry_question_skips_ssh_proxy_command() {
        let stdio = Cmd::Fly(FlyArgs {
            public_key: "abc".to_string(),
            stdio: true,
            relay_url: vec![],
        });
        assert!(!should_ask_about_telemetry(&stdio));
    }

    /// Reporting commands are not a setup step.
    #[test]
    fn telemetry_question_skips_read_only_commands() {
        assert!(!should_ask_about_telemetry(&Cmd::List));
        assert!(!should_ask_about_telemetry(&Cmd::Version));
        assert!(!should_ask_about_telemetry(&Cmd::Paths));
        let status = Cli::try_parse_from(["pigeons", "service", "status"]).unwrap();
        assert!(!should_ask_about_telemetry(&status.cmd));
    }

    /// Regression: the ID is not validated until after the name is derived, so
    /// truncating it by byte index panicked on any multi-byte input.
    #[test]
    fn default_route_name_does_not_split_multibyte_characters() {
        // 9 characters in, 8 characters out — and crucially, no panic.
        assert_eq!(
            default_route_name("日本語テストデータ"),
            "pigeon-日本語テストデー"
        );
    }
}
