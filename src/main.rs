//! The `runvil` command: run any runvil prompt through the gateway.
//!
//! `runvil <PROMPT> [--input <PATH>] [--file <NAME=PATH>]... [--args <TEXT>]
//! [--output <PATH>] [--model <ID>] [--mcp <PATH>] [--verbose]` runs the
//! prompt file through the Harness. `--input` is written to the prompt's
//! declared `input:` file, each `--file` puts one more file in the run's
//! store under NAME before the run starts (a prompt reads it with
//! `store.read`), `--args` is the run's argument text, and the prompt's
//! declared `output:`
//! file is written to stdout, or to `--output` when given. A prompt that
//! declares no `output:` file writes the run's final text instead. The run
//! takes its name from the prompt's file stem.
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
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use harness_gateway_client::{GatewayBroker, GatewayEndpoint, GatewaySearch, SecretString};
use plugin_web::SEARCH_PROVIDER;
use runvil::harness::{Packs, Timer};
use runvil::plugin::{HostServices, PackRegistry, ServiceKey, TOKIO_RUNTIME};
use runvil::vfs::{Origin, VfsRef};
use runvil::{BoxFuture, Harness, Host, RunControl, RunSetup};
use serde_json::Value;

use crate::progress::ProgressRecorder;

/// The key the Host's tokio runtime is provided under, for the Plugins
/// that spawn their work on it.
const RUNTIME: ServiceKey<tokio::runtime::Handle> = ServiceKey::new(TOKIO_RUNTIME);

/// The command-line interface.
#[derive(Debug, Parser)]
#[command(version, about = "Run a runvil prompt through the gateway")]
struct Cli {
    /// The prompt file to run.
    prompt: PathBuf,
    /// Write the file at PATH to the prompt's declared `input:` file.
    #[arg(long, value_name = "PATH")]
    input: Option<PathBuf>,
    /// Put the file at PATH in the run's store as NAME before the run
    /// starts. Repeat for each file; a prompt reads them with `store.read`.
    #[arg(long = "file", value_name = "NAME=PATH", value_parser = parse_store_file)]
    files: Vec<StoreFile>,
    /// The prompt's arguments, passed verbatim: a JSON object for a prompt
    /// that declares `args:`, or plain text.
    #[arg(long, value_name = "TEXT", default_value = "")]
    args: String,
    /// Write the prompt's output to PATH instead of stdout.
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

/// One `--file`: a file on disk and the store name the run sees it under.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoreFile {
    /// The name in the run's store, such as `controversy_scan.json`.
    name: String,
    /// The file on disk whose text is stored.
    path: PathBuf,
}

/// Parses `NAME=PATH` for `--file`.
fn parse_store_file(text: &str) -> std::result::Result<StoreFile, String> {
    let (name, path) = text
        .split_once('=')
        .ok_or_else(|| format!("expected NAME=PATH, got {text:?}"))?;
    let name = name.trim();
    if name.is_empty() || path.is_empty() {
        return Err(format!("expected NAME=PATH, got {text:?}"));
    }
    Ok(StoreFile {
        name: name.to_owned(),
        path: PathBuf::from(path),
    })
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

/// Runs the prompt `cli` names and writes its declared output.
///
/// # Errors
/// Returns an error if a gateway variable is unset and no local gateway is
/// running, the prompt, input, or MCP file cannot be read, the gateway model list cannot
/// be fetched or omits the selected model, the run fails, the run is
/// cancelled ([`Cancelled`]), the prompt did not produce its declared
/// output, or the output cannot be written.
async fn run(cli: Cli) -> Result<()> {
    let name = prompt_name(&cli.prompt)?;
    let (base_url, key) = gateway()?;
    if cli.verbose {
        eprintln!("gateway at {base_url}");
    }
    let source = tokio::fs::read_to_string(&cli.prompt)
        .await
        .with_context(|| format!("read prompt file {}", cli.prompt.display()))?;
    let input_text = match &cli.input {
        Some(path) => Some(
            tokio::fs::read_to_string(path)
                .await
                .with_context(|| format!("read input file {}", path.display()))?,
        ),
        None => None,
    };
    let vfs = seeded_store(&cli.files).await?;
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
    let services = host_services(GatewaySearch::new(endpoint.clone(), key.clone()));
    let prompt_file = name.clone();
    let host = Arc::new(Host {
        packs: Packs::new(pack_registry(&services, servers)),
        prompts: Arc::new(move |wanted: &str| {
            if wanted == prompt_file {
                Ok(source.clone())
            } else {
                let code = runvil::ErrorCode::NotFound;
                Err(runvil::Error::new(
                    code,
                    format!("no prompt named {wanted}: runvil runs one prompt file"),
                    code.prose(),
                ))
            }
        }),
        timer: Arc::new(TokioTimer),
    });
    let prompt = host
        .parse(&name)
        .with_context(|| format!("parse the {name} prompt"))?;
    let declares_output = prompt.frontmatter().output().is_some();

    let setup = RunSetup {
        vfs,
        selected_model: selected_model(cli.model.as_deref()),
        args: cli.args,
        input_text,
        ..RunSetup::new(
            Arc::new(ProgressRecorder {
                verbose: cli.verbose,
            }),
            Arc::new(GatewayBroker::new(endpoint, key)),
        )
    };
    let harness = Harness::new(host, prompt, setup);
    let ctrl_c = tokio::spawn(cancel_on_ctrl_c(harness.control()));
    let report = harness.run().await;
    ctrl_c.abort();
    let report = report.with_context(|| format!("run the {name} prompt"))?;

    let final_text = match report.result {
        Ok(final_text) => final_text,
        Err(error) if error.is_canceled() => return Err(Cancelled.into()),
        Err(error) => bail!("run failed ({}): {}", error.code.tag(), error.message),
    };
    let text = if declares_output {
        report
            .output
            .map_err(|error| anyhow!("{}", error.message))
            .context("the prompt did not produce its declared output")?
    } else {
        final_text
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

/// Returns a fresh store holding each `--file` under its name.
///
/// # Errors
/// Returns an error when a file cannot be read or stored.
async fn seeded_store(files: &[StoreFile]) -> Result<VfsRef> {
    let vfs = VfsRef::default();
    if files.is_empty() {
        return Ok(vfs);
    }
    let store = vfs
        .acquire_store(Origin::new("runvil --file"))
        .map_err(|error| anyhow!("{error}"))
        .context("open the run's store")?;
    for file in files {
        let bytes = tokio::fs::read(&file.path)
            .await
            .with_context(|| format!("read --file {}", file.path.display()))?;
        store
            .write(&file.name, &bytes)
            .map_err(|error| anyhow!("{error}"))
            .with_context(|| format!("store --file {} as {}", file.path.display(), file.name))?;
    }
    Ok(vfs)
}

/// Returns the Host-wide services the Plugins read at install: the search
/// provider `web/search` runs through, and the runtime `web` and the MCP
/// servers spawn their work on.
fn host_services(search: GatewaySearch) -> HostServices {
    let mut services = HostServices::new();
    // Two valid, distinct keys into an empty map, so neither call can be
    // refused.
    let _ = services.provide(&SEARCH_PROVIDER, Arc::new(search));
    let _ = services.provide(&RUNTIME, Arc::new(tokio::runtime::Handle::current()));
    services
}

/// Builds the Pack registry over the `web` Pack and the `mcp` Pack, with
/// `servers`, the `mcpServers` object of the MCP file, as the latter's
/// configuration. The built-in `subagents` comes with every registry.
///
/// A Plugin that inserts no Pack is reported to stderr; a run that declares
/// its Pack under `uses:` then fails at startup naming it.
fn pack_registry(services: &HostServices, servers: Value) -> PackRegistry {
    let mut packs = PackRegistry::new();
    if let Err(error) = plugin_web::install(&mut packs, Value::Null, services) {
        eprintln!("warning: the web Plugin inserted no Pack: {error}");
    }
    let config = Value::Object(serde_json::Map::from_iter([("mcp".to_owned(), servers)]));
    if let Err(error) = plugin_mcp::install(&mut packs, config, services) {
        eprintln!("warning: the mcp Plugin inserted no Pack: {error}");
    }
    packs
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

/// Sleeps on tokio's timer.
#[derive(Debug)]
struct TokioTimer;

impl Timer for TokioTimer {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(duration))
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

    use super::{Cli, StoreFile, gateway_origin, parse_store_file, prompt_name, selected_model};

    #[test]
    fn parser_takes_the_prompt_and_every_option() {
        let cli = Cli::parse_from(["runvil", "prompts/agora-author-advocacy.md"]);
        assert_eq!(cli.prompt, Path::new("prompts/agora-author-advocacy.md"));
        assert_eq!(cli.input, None);
        assert_eq!(cli.files, []);
        assert_eq!(cli.args, "");
        assert_eq!(cli.output, None);
        assert_eq!(cli.model, None);
        assert_eq!(cli.mcp, None);
        assert!(!cli.verbose);

        let cli = Cli::parse_from([
            "runvil",
            "p.md",
            "--input",
            "paper.md",
            "--file",
            "scan.json=data/scan.json",
            "--file",
            "category.json=c.json",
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
        assert_eq!(cli.input.as_deref(), Some(Path::new("paper.md")));
        assert_eq!(
            cli.files,
            [
                StoreFile {
                    name: "scan.json".to_owned(),
                    path: "data/scan.json".into()
                },
                StoreFile {
                    name: "category.json".to_owned(),
                    path: "c.json".into()
                },
            ]
        );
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
    fn store_file_needs_a_name_and_a_path() {
        assert!(parse_store_file("scan.json").is_err());
        assert!(parse_store_file("=scan.json").is_err());
        assert!(parse_store_file("scan.json=").is_err());
        assert_eq!(
            parse_store_file("a.json=x=y.json"),
            Ok(StoreFile {
                name: "a.json".to_owned(),
                path: "x=y.json".into()
            })
        );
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
