//! The `runvil` command: run any runvil prompt through the gateway.
//!
//! `runvil <PROMPT> [--args <TEXT>] [--output <PATH>] [--model <ID>]
//! [--mcp <PATH>] [--verbose]` runs the prompt file through the Harness.
//! `--args` is the run's argument text, and the run's final text, the value
//! the prompt returns, is written to stdout, or to `--output` when given.
//! The run takes its name from the prompt's file stem.
//!
//! Every model round and web search goes through the gateway: by default
//! the local gateway, found through its discovery file in `~/.runvil/run`.
//! `RUNVIL_GATEWAY_URL` (the gateway origin; a trailing `/v1` is dropped)
//! overrides its address and `RUNVIL_GATEWAY_API_KEY` its key; either may
//! be set alone, and what is unset comes from the discovery file. `--model` selects the
//! gateway model; without it, the run binds the first chat model the
//! gateway lists.
//!
//! Every run can declare the `web` Pack, which gives it `web/fetch` and
//! `web/search`, the `mcp` Pack over every server of the MCP file (see
//! [`mcp`]), which gives it `mcp/get_dynamic_tools` and
//! `mcp/call_dynamic_tool`, and the built-in `subagents`. Without
//! `--verbose` only the output and any error are printed; `--verbose`
//! adds, on stderr, the gateway and MCP file in use and every run event
//! with its tool calls, full tool results, Lua log messages, and model
//! replies. Ctrl-C cancels the run and exits with status 130.

mod mcp;
mod progress;

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;
use harness_gateway_client::{
    GatewayBroker, GatewayEndpoint, SecretString, TokioTimer, provide_gateway_resources,
};
use plugin_web::Web;
use runvil::harness::{FindFilePrompt, HostResources};
use runvil::{Harness, Host, RunControl, RunSetup};
use serde_json::Value;

use crate::progress::ProgressRecorder;

/// The command-line interface.
#[derive(Debug, Parser)]
#[command(version, about = "Run a runvil prompt through the gateway")]
struct Cli {
    /// The prompt file to run.
    prompt: PathBuf,
    /// The prompt's arguments, passed verbatim as the text of one JSON
    /// object, which the run checks against the prompt's `args:`.
    #[arg(long, value_name = "JSON", default_value = "{}")]
    args: String,
    /// Write the run's final text to PATH instead of stdout.
    #[arg(long, value_name = "PATH")]
    output: Option<PathBuf>,
    /// The gateway model id the prompt's model roles bind to; defaults to the
    /// first chat model the gateway lists.
    #[arg(long, value_name = "ID")]
    model: Option<String>,
    /// The `mcp.json` file whose `mcpServers` the run connects to; defaults
    /// to the first `mcp.json` beside the executable, in the working
    /// directory, or in ~/.runvil.
    #[arg(long, value_name = "PATH")]
    mcp: Option<PathBuf>,
    /// Print the MCP file in use and every run event to stderr, with every
    /// tool call and its arguments, every tool result in full, Lua log
    /// messages, and model replies. Without it only errors are printed.
    #[arg(short, long)]
    verbose: bool,
}

/// The run was cancelled by Ctrl-C before it completed.
#[derive(Debug)]
struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("run cancelled")
    }
}

impl Error for Cancelled {}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:?}");
            let cancelled = error.chain().any(<dyn Error>::is::<Cancelled>);
            ExitCode::from(if cancelled { 130 } else { 1 })
        }
    }
}

/// Runs the prompt `cli` names and writes its final text.
///
/// # Errors
/// Returns an error if a gateway variable is unset and no local gateway is
/// running, the prompt or MCP file cannot be read or parsed, the run fails,
/// the run is cancelled ([`Cancelled`]), or the output cannot be written.
async fn run(cli: Cli) -> Result<()> {
    let name = prompt_name(&cli.prompt)?;
    let (base_url, key) = gateway()?;
    if cli.verbose {
        eprintln!("gateway at {base_url}");
    }
    let servers = match mcp::locate(cli.mcp.as_deref())? {
        Some(path) => {
            if cli.verbose {
                eprintln!("MCP servers from {}", path.display());
            }
            mcp::read_servers(&path)?
        }
        None => Value::Null,
    };

    let endpoint =
        GatewayEndpoint::new(&format!("{base_url}/v1")).context("read the gateway URL")?;
    let key = SecretString::new(key).context("read the gateway key")?;
    let mut resources = HostResources::new();
    let search = (endpoint.clone(), key.clone());
    provide_gateway_resources(&mut resources, move || Some(search.clone()))
        .context("offer the gateway's web search to the Plugins")?;
    let runtime = tokio::runtime::Handle::current();
    let host = Host::builder(FindFilePrompt::new(name.clone(), cli.prompt.clone()))
        .with_resources(resources)
        .with_plugin(runvil_plugin_sdk::entry::<Web>)
        .with_rust_plugin(move |packs| plugin_mcp::install(packs, servers, runtime))
        .build();
    let _host = OffRuntimeDrop(Some(Arc::clone(&host)));
    for failure in host
        .plugin_reports()
        .iter()
        .flat_map(runvil::harness::PluginReport::failures)
    {
        eprintln!("warning: {}", failure.message);
    }
    let prompt = host
        .parse(&name)
        .with_context(|| format!("parse the {name} prompt"))?;

    let mut setup = RunSetup::new(
        ProgressRecorder {
            verbose: cli.verbose,
        },
        GatewayBroker::new(endpoint, key),
        TokioTimer,
    )
    .args(cli.args);
    if let Some(model) = selected_model(cli.model.as_deref()) {
        setup = setup.selected_model(model);
    }
    let harness = Harness::new(host, prompt, setup);
    let ctrl_c = tokio::spawn(cancel_on_ctrl_c(harness.control()));
    let report = harness.run().await;
    ctrl_c.abort();
    let report = report.with_context(|| format!("run the {name} prompt"))?;

    let text = match report.result {
        Ok(text) => text,
        Err(error) if error.is_canceled() => return Err(Cancelled.into()),
        Err(error) => bail!("run failed ({}): {}", error.code.tag(), error.message),
    };
    match &cli.output {
        Some(path) => {
            tokio::fs::write(path, &text)
                .await
                .with_context(|| format!("write the output to {}", path.display()))?;
            println!("{}", path.display());
        }
        None => write_stdout(text.as_bytes())?,
    }
    Ok(())
}

/// Holds a handle to the Host and drops it on a thread of its own, so the
/// Host's last handle never drops inside the async runtime: the linked web
/// Plugin owns a tokio runtime, which tokio refuses to drop there.
struct OffRuntimeDrop(Option<Arc<Host>>);

impl Drop for OffRuntimeDrop {
    fn drop(&mut self) {
        if let Some(host) = self.0.take() {
            let _ = std::thread::spawn(move || drop(host)).join();
        }
    }
}

/// Cancels the run on the first Ctrl-C.
///
/// A failure to register the signal listener is reported to stderr rather
/// than discarded: the run simply stays non-cancellable in that case.
async fn cancel_on_ctrl_c(control: RunControl) {
    match tokio::signal::ctrl_c().await {
        Ok(()) => control.cancel(),
        Err(error) => {
            eprintln!("warning: cannot listen for Ctrl-C, run is not cancellable: {error}");
        }
    }
}

/// Returns the name the run takes from its prompt file: the file stem.
fn prompt_name(prompt: &Path) -> Result<String> {
    prompt
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|stem| !stem.is_empty())
        .map(str::to_owned)
        .with_context(|| {
            format!(
                "the prompt path {} has no usable file name",
                prompt.display()
            )
        })
}

/// Returns the explicit model selection, trimmed.
///
/// A missing or blank selection is `None`, which the Harness resolves to the
/// first model the gateway lists.
fn selected_model(model: Option<&str>) -> Option<String> {
    model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
}

/// Returns the gateway origin and key: each from its environment variable
/// when set, else from the local gateway's discovery file.
fn gateway() -> Result<(String, String)> {
    let endpoint = env_optional("RUNVIL_GATEWAY_URL")?
        .map(|value| gateway_origin(&value))
        .filter(|value| !value.is_empty());
    let token = env_optional("RUNVIL_GATEWAY_API_KEY")?
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    match (endpoint, token) {
        (Some(endpoint), Some(token)) => Ok((endpoint, token)),
        (endpoint, token) => {
            let (local_endpoint, local_token) = local_gateway()?;
            Ok((
                endpoint.unwrap_or(local_endpoint),
                token.unwrap_or(local_token),
            ))
        }
    }
}

/// Returns the origin and key of the gateway running on this machine, read
/// from the discovery file it writes once bound, `~/.runvil/run/gateway.json`.
///
/// # Errors
/// Returns an error when the home directory is unknown, no gateway wrote
/// the file, or the file lacks a port or key.
fn local_gateway() -> Result<(String, String)> {
    let path = std::env::home_dir()
        .context("find the home directory")?
        .join(".runvil/run/gateway.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => bail!(
            "no local gateway is running: start ~/Runvil/runvil-gateway, or set \
             RUNVIL_GATEWAY_URL and RUNVIL_GATEWAY_API_KEY for another gateway"
        ),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read the gateway discovery file {}", path.display()));
        }
    };
    let file: Value = serde_json::from_str(&text)
        .with_context(|| format!("parse the gateway discovery file {}", path.display()))?;
    let port = file["port"].as_u64().filter(|port| *port > 0);
    let key = file["api_key"].as_str().filter(|key| !key.is_empty());
    match (port, key) {
        (Some(port), Some(key)) => Ok((format!("http://127.0.0.1:{port}"), key.to_owned())),
        _ => bail!(
            "the gateway discovery file {} has no port or key",
            path.display()
        ),
    }
}

/// Returns the gateway origin for `url`: trimmed, without trailing slashes
/// or a `/v1` suffix.
fn gateway_origin(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    url.strip_suffix("/v1")
        .unwrap_or(url)
        .trim_end_matches('/')
        .to_owned()
}

/// Reads an optional environment variable, distinguishing an absent
/// variable (`Ok(None)`) from a present-but-unreadable one.
fn env_optional(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error @ std::env::VarError::NotUnicode(_)) => {
            Err(error).with_context(|| format!("read environment variable {name}"))
        }
    }
}

/// Writes bytes to stdout verbatim, flushing before return.
fn write_stdout(bytes: &[u8]) -> Result<()> {
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(bytes)
        .and_then(|()| stdout.flush())
        .context("write the output to stdout")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::Parser;

    use super::{Cli, gateway_origin, prompt_name, selected_model};

    #[test]
    fn parser_takes_the_prompt_and_every_option() {
        let cli = Cli::parse_from(["runvil", "prompts/agora-author-advocacy.md"]);
        assert_eq!(cli.prompt, Path::new("prompts/agora-author-advocacy.md"));
        assert_eq!(cli.args, "{}");
        assert_eq!(cli.output, None);
        assert_eq!(cli.model, None);
        assert_eq!(cli.mcp, None);
        assert!(!cli.verbose);

        let cli = Cli::parse_from([
            "runvil",
            "p.md",
            "--args",
            r#"{"id": "P2300R10"}"#,
            "--output",
            "out.json",
            "--model",
            "analyst",
            "--mcp",
            "mcp.json",
            "-v",
        ]);
        assert_eq!(cli.args, r#"{"id": "P2300R10"}"#);
        assert_eq!(cli.output.as_deref(), Some(Path::new("out.json")));
        assert_eq!(cli.model.as_deref(), Some("analyst"));
        assert_eq!(cli.mcp.as_deref(), Some(Path::new("mcp.json")));
        assert!(cli.verbose);
    }

    #[test]
    fn parser_requires_a_prompt() {
        assert!(Cli::try_parse_from(["runvil"]).is_err());
        assert!(Cli::try_parse_from(["runvil", "p.md", "extra"]).is_err());
    }

    #[test]
    fn prompt_name_uses_file_stem() {
        let name = |path: &str| prompt_name(Path::new(path)).ok();
        assert_eq!(
            name("/code/prompts/agora-author-advocacy.md").as_deref(),
            Some("agora-author-advocacy")
        );
        assert_eq!(name("hello").as_deref(), Some("hello"));
        assert_eq!(name("/"), None);
        assert_eq!(name(""), None);
    }

    #[test]
    fn selected_model_trims_or_defers() {
        assert_eq!(selected_model(None), None);
        assert_eq!(selected_model(Some("  ")), None);
        assert_eq!(
            selected_model(Some(" analyst ")).as_deref(),
            Some("analyst")
        );
    }

    #[test]
    fn gateway_origin_strips_v1() {
        for url in [
            "http://gw:8080",
            "http://gw:8080/",
            "http://gw:8080/v1",
            " http://gw:8080/v1/ ",
        ] {
            assert_eq!(gateway_origin(url), "http://gw:8080", "for {url:?}");
        }
    }
}
