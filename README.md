# runvil-cli

`runvil` runs any runvil prompt from the command line through the
runvil gateway. It is the generic form of `paperweight`: instead of one
embedded prompt and a paper-store lookup, it takes any prompt file and any
input file.

Every run can declare these Packs under `uses:`:

- `web`, with `web/search` and `web/fetch`, through the gateway.
- `mcp`, one Pack over every server in `mcp.json`, with
  `mcp/get_dynamic_tools`, which lists each server's namespace, status,
  and tools, and `mcp/call_dynamic_tool`, which calls a server's tool by
  `namespace` and `toolName`. A namespace is the server's name as
  `mcp.json` writes it.
- `subagents`, which every run has built in.

## Build

`runvil` builds against a runvil-harness checkout beside this repository,
at `../runvil-harness`.

```
cargo build --release
```

## Run

`runvil` attaches to the local gateway through its discovery file in
`~/.runvil/run`, so start `~/Runvil/runvil-gateway` (or Runvil) first.
`RUNVIL_GATEWAY_URL` overrides the gateway's address and
`RUNVIL_GATEWAY_API_KEY` its key; either may be set alone, and what is
unset comes from the discovery file.

```
runvil <PROMPT> [--input <PATH>] [--file <NAME=PATH>]... [--args <TEXT>] [--output <PATH>] [--model <ID>] [--mcp <PATH>] [--verbose]
```

- `--input` is written to the prompt's declared `input:` file.
- `--file NAME=PATH` puts the file at PATH in the run's store as NAME
  before the run starts; repeat it for each file. A prompt that needs more
  than its one `input:` file reads the others with `store.read`.
- `--args` is the run's argument text: a JSON object for a prompt that
  declares `args:`, or plain text.
- The prompt's declared `output:` file goes to stdout, or to `--output`. A
  prompt that declares no output writes the run's final text.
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
runvil prompts/paper-category-classifier.md --args P4003R2
```

`prompts/paper-dossier.md` is a tour of the prompt language. It reads a paper
through paper-mcp, researches it in the archive and on the web, and writes a
one-page dossier:

```
runvil prompts/paper-dossier.md --args '{"paper": "P4003R2", "focus": "frame allocation"}'
```
