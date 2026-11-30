# runvil-cli

`runvil` runs any runvil prompt from the command line through the
runvil gateway. It is the generic form of `paperweight`: instead of one
embedded prompt and a paper-store lookup, it takes any prompt file and its
arguments.

Every run can declare these Packs under `uses:`:

- `web`, with `web/search` and `web/fetch`, through the gateway.
- `mcp`, one Pack over every server in `mcp.json`, with
  `mcp/get_dynamic_tools`, which lists each server's namespace, status,
  and tools, and `mcp/call_dynamic_tool`, which calls a server's tool by
  `namespace` and `toolName`. A namespace is the server's name as
  `mcp.json` writes it.
- `subagents`, which every run has built in.

## Build

`runvil` builds against a runvil-harness checkout and a runvil-plugin-web
checkout beside this repository, at `../runvil-harness` and
`../runvil-plugin-web`.

```
cargo build --release
```

## Run

`runvil` attaches to the local gateway through its discovery file in
`~/.runvil/run`, so start the gateway first.
`RUNVIL_GATEWAY_URL` overrides the gateway's address and
`RUNVIL_GATEWAY_API_KEY` its key; either may be set alone, and what is
unset comes from the discovery file.

```
runvil <PROMPT> [--args <TEXT>] [--output <PATH>] [--model <ID>] [--mcp <PATH>] [--verbose]
```

- `--args` is the run's arguments, the text of one JSON object, which the
  run checks against the prompt's `args:`. The default is `{}`.
- The run's final text, the value the prompt returns, goes to stdout, or to
  `--output`.
- `--model` picks the gateway model; the default is the first chat model the
  gateway lists.
- `--mcp` names the `mcp.json` file. Without it, `runvil` uses the first
  `mcp.json` beside the executable, in the working directory, or in
  `~/.runvil`. Values may use `${env:NAME}`.
- Without `--verbose` only the output and any error are printed.
  `--verbose` prints the gateway and MCP file in use and every run event,
  with every tool call, tool result, Lua log, and model reply, to stderr.

Ctrl-C cancels the run and exits with status 130.

## Examples

```
runvil prompts/hello.md
```

`prompts/paper-category-classifier.md` reads a WG21 paper by id through the
paper-mcp server and prints `process paper = true` or `process paper = false`.
Copy `mcp.example.json` to `mcp.json`, make sure `PAPER_MCP_TOKEN` is set,
and run:

```
runvil prompts/paper-category-classifier.md --args '{"paper": "P4003R2"}'
```

`prompts/paper-dossier.md` is a tour of the prompt language. It reads a paper
through paper-mcp, researches it in the archive and on the web, and writes a
one-page dossier:

```
runvil prompts/paper-dossier.md --args '{"paper": "P4003R2", "focus": "frame allocation"}'
```

### The paperweight prompt

The `paperweight` binary embeds `crates/paperweight/paperweight.md` from
wg21-paperflow and looks the paper up in the paper store itself. To run that
prompt manually through `runvil` instead, pass the paper's markdown text, not
its id, as `args.paper`. `--args` must be a JSON object, so the file's text
is wrapped into one first:

```
/home/jason/.local/bin/runvil /code/wg21-paperflow/crates/paperweight/paperweight.md --args "$(python3 -c 'import json,sys; print(json.dumps({"paper": open(sys.argv[1]).read()}))' /code/wg21-paperflow/data/paperstore/p0014r1.md)"
```

Or, with `jq`:

```
/home/jason/.local/bin/runvil /code/wg21-paperflow/crates/paperweight/paperweight.md --args "$(jq -Rs '{paper: .}' /code/wg21-paperflow/data/paperstore/p0014r1.md)"
```

The report is the run's final text, so it goes to stdout, or to `--output`.

## The debian-dev VM

On the debian-dev VM the binaries live in `/home/jason/.local/bin`:

| Binary | What it is |
|---|---|
| `/home/jason/.local/bin/runvil` | This cli. |
| `/home/jason/.local/bin/runvil-gateway` | The gateway, built from `/code/runvil-gateway` without the settings page (`--no-default-features --features local,web-search,stt`), so its build needs no Node modules. |
| `/home/jason/.local/bin/paperweight` | paperweight, built from wg21-paperflow (`cargo build --release --locked -p paperweight`). |

The gateway's config is `~/.runvil/gateway.toml`. It binds `127.0.0.1:8081`,
and its `[server]` table holds its key. The gateway writes its discovery
file, `~/.runvil/run/gateway.json`, once it is bound.

The source checkouts are under `/code`: `runvil-cli`, `runvil-harness`,
`runvil-plugin-web`, `runvil-gateway`, and `wg21-paperflow`, whose paper
store is `/code/wg21-paperflow/data`. Builds go to a target directory under
`/tmp`, so no build output lands in `/code`, and the binary is then copied
into `/home/jason/.local/bin`:

```
CARGO_TARGET_DIR=/tmp/runvil-cli-target cargo build --release
cp /tmp/runvil-cli-target/release/runvil /home/jason/.local/bin/runvil
```

Start the gateway in one terminal:

```
/home/jason/.local/bin/runvil-gateway --no-tray
```

Then, in another, run a prompt:

```
/home/jason/.local/bin/runvil /code/runvil-harness/prompts/hello.md
```

To run the `paperweight` binary on a paper, make sure `RUNVIL_GATEWAY_URL` is
`http://127.0.0.1:8081/v1`, `RUNVIL_GATEWAY_API_KEY` is the gateway's key,
and `WG21_DATA_DIR` is `/code/wg21-paperflow/data`, then:

```
/home/jason/.local/bin/paperweight P0014R1
```
