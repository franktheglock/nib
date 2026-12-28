# nib

A tiny multi-provider coding agent for the terminal, built for a Raspberry Pi 3B.
One static ~3 MB binary with no runtime dependencies; uses only a few MB of RAM.
Works with Claude, GPT, Gemini, OpenRouter, xAI, Mistral, DeepSeek, Groq, llama.cpp and Ollama.

**[nibai.dev](https://nibai.dev)**

## Install

```sh
# Linux, macOS, Raspberry Pi
curl -fsSL https://nibai.dev/install.sh | sh
```

```powershell
# Windows (PowerShell). nib runs commands with Git Bash: install Git for Windows first.
irm https://nibai.dev/install.ps1 | iex
```

Or download a build from [Releases](https://github.com/franktheglock/nib/releases), or build from source
with `cargo install --git https://github.com/franktheglock/nib`.

To update, run `nib update` (or `/update` inside nib). It downloads the latest release, checks it against the
release's SHA-256 sums, and replaces the binary in place. nib also tells you once a day when a newer version
is out (`"update_check": false` in `config.json` turns that off).

Then set a key for any provider below (or `/login` inside nib, or `/connect` to a local server) and run `nib`
in a project folder:

```sh
export ANTHROPIC_API_KEY=sk-ant-...
cd ~/some/project && nib
```

## Use

```
nib                         interactive session in the current directory
nib "fix the failing test"  start with a prompt
nib -p "explain main.rs"    one-shot, prints the answer (pipe-friendly; tool chatter goes to stderr)
git diff | nib -p "review this"
nib -c                      continue the last conversation here      nib -r   pick one
nib -m openai:gpt-6.3-astra pick a model        --auto-edit / --yolo   permission modes
nib -y                      start in yolo mode (never asks)
nib --auto                  start in auto mode (a model approves safe tool calls)
nib update                  update to the latest release
```

`nib` opens a full-screen TUI: a scrolling transcript, a multi-line input box, and a status bar
(model · effort · permission mode · context used · cost). Type `/` for a command popup.
The terminal tab is named after the conversation (`nib · fix the fan curve`), with a spinner while nib
works and `?` while it waits for you. Set `"terminal_title": false` in `config.json` to turn that off.

| Key | |
|---|---|
| enter / shift+enter (alt+enter, ctrl+j, trailing `\`) | send / newline (shift+enter needs a terminal with the kitty keyboard protocol: kitty, WezTerm, Ghostty, foot, iTerm2…) |
| esc or ctrl+c | interrupt the agent (kills running commands); ctrl+c twice on empty input quits, ctrl+d quits |
| shift+tab | cycle permission mode ask → auto-edit → auto → yolo (works mid-turn) |
| ctrl+t | cycle thinking effort low → medium → high → xhigh → max (next request, even mid-turn) |
| ↑ / ↓ | history (persists) · pgup/pgdn or mouse wheel scroll |
| drag | select transcript text; it's copied to your clipboard on release (OSC 52: works over SSH in Windows Terminal, iTerm2, kitty, WezTerm, Ghostty, foot, Alacritty; tmux needs `set -g set-clipboard on`). Shift+drag uses the terminal's own selection instead |
| ctrl+o | expand / collapse folded tool calls (or click the `▸ N tool calls` line) |
| ctrl+v (or alt+v, `/paste`) | paste an image or file from the clipboard, over SSH too (see below) |
| ctrl+l | redraw the screen |
| tab | complete `/commands` and `@paths`; on an empty input, take the suggested message (→ works too) |

**Suggestions.** When a turn ends, nib predicts what you'll type next ("run the tests", "commit this") and shows
it dimmed in the empty input. Tab or → puts it there to edit or send; typing anything else ignores it. When the next
step isn't obvious, nothing is shown. It's one small extra request to the model you're using, made while nib is idle and
dropped the moment you send something. It reuses the conversation's prompt cache, and nib skips it in long
conversations on paid providers that don't cache. It counts toward `/cost`; `/suggest off` turns it off.

Shell commands show their last few lines of output live while they run. File writes and edits stream in as
the model writes them. Long previews show 12 lines and "… N more lines"; click one to see all of it, and click again to fold it. When the model moves on to
its answer, a run of two or more tool calls folds into one `▸ 3 tool calls: bash ×2, edit_file` line.
Commands run without a terminal, so anything that would prompt (git credentials, ssh, sudo) fails
straight away instead of hanging.

`@path` attaches a file or image (`@"path with spaces"` works too), `!cmd` runs a shell command yourself and hands the output to the agent with
your next message. You can keep typing while the agent works: a message reaches the model at its next step (right after the
current tool call finishes), not after the whole turn. Commands typed meanwhile run when the turn ends.

**Pasting images and files.** Press ctrl+v (alt+v if your terminal keeps ctrl+v for itself), or drop a file on the
terminal. What you paste shows up as `@image.png` in your message. How it gets there depends on where nib runs:

- **On your own machine**, nib reads the system clipboard. Linux needs `wl-clipboard` or `xclip`.
- **Over SSH in a terminal with kitty's clipboard protocol** (OSC 5522), ctrl+v reads your computer's clipboard through the
  terminal, which may ask you to allow it. This doesn't work inside tmux.
- **Over SSH in any other terminal**, nib shows a link. Open it on your computer or phone and paste, drop or pick files
  there; they land in your message. If your browser can't reach the machine, nib also gives you the `ssh -L` command that
  makes it work. `/paste link` shows the link any time. The page can only send files (up to 32 MB each) to nib, needs the
  token in the link, and closes 15 minutes after its last use. It's plain HTTP, so use the `ssh -L` route on networks
  you don't trust.

The web UI (`--serve`) takes pasted and dropped files too, and has a + button. Images can be PNG, JPEG, GIF or WebP. nib scales
big ones down if ImageMagick, ffmpeg or (on macOS) sips is there. The model can also open images itself with `read_file`. If
a model can't see images, nib tells you and sends the conversation without them. Other binary files aren't put in the message;
the agent is told where they are.

**Scratchpad.** Each conversation has a private directory, `~/.local/share/nib/scratch/<conversation>/`, for what you paste and for
the agent's temporary files, so they stay out of your project. The agent's file tools work there without asking; commands get its
path as `$NIB_SCRATCHPAD`. It's deleted once the conversation hasn't been used for 30 days.

| Command | |
|---|---|
| `/paste [link]` | paste an image or file from the clipboard; `link` shows a page to send files from another device |
| `/connect host:port [name]` | add a llama.cpp / Ollama / LM Studio / vLLM server, then pick a model |
| `/login [provider] [key]` | sign in: pick **Subscription** or **API key** (any provider, including a llama.cpp/Ollama server started with an API key); keys are validated and stored in `~/.config/nib/credentials.json`, mode 600 · `/logout` |
| `/model [provider:model]` | model picker (shows context size and which llama.cpp models are loaded), or switch directly |
| `/effort`, `/mode` | pickers, or `/effort high`, `/mode yolo` |
| `/automodel [provider:model\|same]` | the model auto mode uses to check tool calls (a picker without an argument) |
| `/suggest [on\|off]` | suggest your next message after each turn (on by default; saved as `suggestions` in `config.json`) |
| `/power [watts] [$/kWh]` | local models: count electricity (`/power 350 0.15`, `/power off`) |
| `/cost` | session cost, last request's tokens, and where the price came from |
| `/usage` | how much of your subscription's limits you've used (5-hour, weekly, monthly for OpenCode Go) |
| `/compact [focus]` | summarize the conversation to free context |
| `/autocompact [N\|off]` | auto-compact when the context is N% full (default 80); also runs mid-task during long tool loops |
| `/search [provider]` | web search provider (picker), `/search key <provider>` to set its key, `/search searxng http://host:8888`, `/search off` |
| `/theme [name\|create]` | color theme picker with live preview, or design your own with nib |
| `/extensions`, `/reload`, `/trust` | list your tools/commands/hooks/skills · reload now · allow this project's `.nib/` |
| `/mcp` | MCP servers: status, tools and their cost in tokens · `/mcp enable\|disable\|restart <server>` · `/mcp trust` |
| `/clear` (or `/new`), `/resume`, `/thinking`, `/init`, `/help`, `/exit` | |

**Web search.** Claude models use Anthropic's built-in server-side search and fetch. Every other model
gets nib's own `web_search` and `web_fetch` tools. `web_fetch` turns HTML into readable text and keeps links;
long pages come in chunks. `/search` picks the provider (asking for its key when it needs one), and `/search key <provider>` changes a stored key:

| Provider | Key | Notes |
|---|---|---|
| brave | `BRAVE_API_KEY` | Brave's own index |
| tinyfish | `TINYFISH_API_KEY` | free up to 12k searches/day; with a key, `web_fetch` also retries pages that block plain requests or need JavaScript through TinyFetch |
| tavily | `TAVILY_API_KEY` | built for agents, returns page extracts |
| exa | `EXA_API_KEY` | neural search with page highlights |
| perplexity | `PERPLEXITY_API_KEY` | Perplexity Search API |
| serper | `SERPER_API_KEY` | Google results |
| jina | `JINA_API_KEY` | Jina search |
| searxng | none | your own instance (`/search searxng http://host:8888`; enable `json` under `search.formats`) |
| duckduckgo | none | default when nothing else is set up; can be rate-limited |

"auto" (the default) uses the first provider above that has a key, then SearXNG, then DuckDuckGo. Choosing
a provider explicitly makes Claude use it too, instead of the built-in search.

**Extending nib.** nib can extend itself (ask it: *"make yourself a tool that shows the CPU temperature"*),
or you can write extensions yourself. They live in `~/.config/nib/`, or in a project's `.nib/` (loaded only
after `/trust`, since they run code), and reload automatically when the files change:

```
tools/cpu_temp.sh            a tool the model can call. Header line:
                               # nib: {"description": "…", "params": {"unit?": "c or f"}, "readonly": true}
                             input JSON on stdin and as $NIB_UNIT; stdout is the result; non-zero exit = error.
                             readonly tools run without asking; others ask like shell commands.
                             Any of .sh .py .js .rb .pl .lua, or chmod +x.
commands/review.md           /review: a prompt template ($ARGUMENTS, $1…; front matter `description:`)
commands/deploy.sh           /deploy: runs the script with the arguments, shows its output
hooks/before_tool*.sh        event JSON on stdin; exit 2 blocks the call, with stdout as the reason
hooks/after_tool*.sh         stdout is appended to the tool result the model sees
hooks/turn_end*.sh           exit 2 sends stdout back to the model to keep working (e.g. failing tests)
skills/<name>/SKILL.md       front matter name/description; listed for the model to read when relevant
```

For anything with UI or state, write an **extension program**: `extensions/<name>.py` or `.mjs`, using
nib's SDK (`import nib`). It runs alongside nib and can add commands, tools and shortcuts, intercept
tool calls and input, and draw UI: dialogs, status-bar text, widgets above or below the input, a
header or footer, and its own components inline or as overlays. Its API mirrors pi's extension API.
See [docs/extensions.md](docs/extensions.md).

**MCP servers.** nib uses tools from [Model Context Protocol](https://modelcontextprotocol.io) servers.
List them under `mcpServers` in `~/.config/nib/config.json`, in the same format as Claude Code and Cursor:

```json
"mcpServers": {
  "fs":     { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."] },
  "github": { "type": "http", "url": "https://api.githubcopilot.com/mcp/",
              "headers": { "Authorization": "Bearer ${GITHUB_TOKEN}" } }
}
```

Local servers (`command`, `args`, `env`) run alongside nib; remote ones (`url`, `headers`) use
streamable HTTP. `${VAR}` and `${VAR:-default}` read the environment. A project's `.mcp.json`
loads after `/mcp trust`. The model sees each tool as `mcp__<server>__<tool>`. Tools the server
marks read-only run without asking, and the others ask like shell commands. To allow a whole server,
add `"mcp__github"` to `allow`. Every tool's description is sent with each request, so
`/mcp` shows what each server costs in tokens. `/mcp disable <server>` turns one off without
removing it. nib uses MCP tools only (no resources or prompts), and for remote servers it uses keys in headers
(no OAuth sign-in yet).

**Shared skills.** Skills installed with [`npx skills`](https://github.com/vercel-labs/skills) (or for other
agents) load too, from `.agents/skills/` and `.claude/skills/` in the project (cwd up to the git root) and
from `~/.agents/skills/`, `~/.config/agents/skills/` and `~/.claude/skills/`. They're instructions, not code,
so project skills need no `/trust`. On a name clash nib's own `skills/` win, then the project's, then the
user-wide ones. `npx skills add <repo> -a universal` (or `-a codex`, `-g` for every project) installs to a
folder nib reads.

**Costs.** The status bar shows the running session cost, priced per provider:

| Provider | Where prices come from |
|---|---|
| Anthropic | built-in table from the official price list (incl. cache reads/writes, web search, Haiku 5.5 long-prompt tier) |
| OpenAI, Gemini, xAI, Mistral, DeepSeek, Groq | that provider's own live price from OpenRouter's public catalog, cached for a day in `~/.local/share/nib` (long-prompt tiers and DeepSeek off-peak hours included) |
| OpenRouter | the exact cost OpenRouter reports for each request |
| llama.cpp, Ollama, LAN servers | free, or electricity: `/power` takes the GPU's draw while generating and your $/kWh; time is llama.cpp's own prompt-processing + generation timings (wall time for other servers) |

Assistant replies render Markdown tables with borders, wrapping cells to fit the terminal.

**Memory.** nib stays around 3 MB with local models and peaked at 20 MB in a stress test of ~700
requests against a 1M-token-context model (the conversation is compacted by `/autocompact`, hard-capped
at 8 MB of text, serialized straight into requests and session files without copies, and the on-screen
transcript keeps ~3 MB of scrollback). Static musl builds use mimalloc, which returns freed memory to the OS.

**Permissions.** Reads and read-only shell commands (`ls`, `rg`, `git diff`, …) run without asking.
Edits show a colored diff and ask `[y]es · [a]lways · [n]o · y[o]lo` (or type what to do instead). `o` allows
this one and switches to yolo mode, so nothing asks again. Start in yolo mode with `nib -y` (`--yolo`).
"Always" on a shell command allow-lists its prefix (e.g. `cargo build`) for the session.

**Auto mode** (`/mode auto`, `nib --auto`, or shift+tab) sits between auto-edit and yolo. Edits inside the
project run as in auto-edit. Before nib would ask about anything else, a model checks the call against
your recent messages, with thinking turned off so the check is quick. Normal work such as builds, tests,
installing the project's dependencies and commits runs straight away, with a one-line reason. Anything that
deletes broadly, force-pushes or publishes, touches secrets, uses sudo, pipes downloads into a shell, or
doesn't follow from what you asked comes back to you with the reason. If the check fails, nib asks you.
By default the check uses the model you're working with. `/automodel` picks a faster or cheaper one,
saved as `auto_model` in `config.json`. Checks count toward `/cost`.

**Project instructions.** `AGENTS.md` (or `CLAUDE.md`) from the project root up to the git root, plus
`~/.config/nib/AGENTS.md`, are added to the system prompt. `/init` writes one for you.

## Providers

`provider:model`, e.g. `anthropic:claude-opus-5-5` (default), `openai:gpt-6.3-astra`,
`openrouter:moonshotai/kimi-k3.1-pro`, `gemini:gemini-4-carbon`, `xai:grok-4.7`, `deepseek:deepseek-flash`,
`groq:...`, `mistral:...`, `ollama:qwen4:35b-a3b`, `llamacpp:...`, `opencode-go:deepseek-v4.1-flash`.
`/model` lists what each provider currently offers. Keys come from `/login` or `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`,
`OPENROUTER_API_KEY`, `GEMINI_API_KEY`, `GROQ_API_KEY`, `DEEPSEEK_API_KEY`, `XAI_API_KEY`, `MISTRAL_API_KEY`,
`OPENCODE_API_KEY`. Ollama and llama.cpp work without a key, or with one if your server requires it.

**OpenCode Go** is a low-cost subscription for open coding models. Run `/login`, choose Subscription,
paste a key from opencode.ai/console (Account → Personal API keys), then pick a model. nib sends the
`x-opencode-session` header Go uses to route and cache each conversation. Requests aren't costed, since
the plan is flat-rate. Any provider can send extra headers from `config.json`, and `{session}` in a value
becomes the conversation's id:
`"providers": {"mine": {"base_url": "…", "headers": {"x-session": "{session}"}}}`.

Claude uses the native Messages API: streaming, adaptive thinking with reasoning summaries, prompt
caching, server-side web search/fetch, and server-side refusal fallbacks (`fallbacks: "default"`,
beta `server-side-fallback-2026-07-01`; on a policy decline the API continues on a fallback model and nib
tells you). Everything else goes through the provider's OpenAI-compatible Chat Completions endpoint.

### Config (optional): `~/.config/nib/config.json`

```json
{
  "model": "anthropic:claude-opus-5-5",
  "effort": "high",
  "mode": "ask",
  "web_tools": true,
  "show_thinking": true,
  "allow": ["cargo build", "cargo test", "make"],
  "providers": {
    "desktop": { "kind": "openai", "base_url": "http://192.168.1.10:11434/v1", "model": "qwen4:35b-a3b" },
    "openrouter": { "headers": { "X-Title": "nib" } }
  }
}
```

Provider fields: `kind` (`openai` or `anthropic`), `base_url`, `api_key_env`, `api_key`, `model`,
`headers`, `extra_body` (merged into every request). `context_window` and `max_tokens` can be set at the top level.

Sessions are saved under `~/.local/share/nib/sessions/`.

## Build

```sh
cargo build --release          # for this machine
```

Release builds for every platform are made by GitHub Actions when a `v*` tag is pushed
(`.github/workflows/release.yml`). To cross-compile static Raspberry Pi binaries yourself:

```
rustup target add aarch64-unknown-linux-musl armv7-unknown-linux-musleabihf
cargo install --locked cargo-zigbuild && pip install ziglang
cargo zigbuild --release --target aarch64-unknown-linux-musl       # 64-bit Raspberry Pi OS
cargo zigbuild --release --target armv7-unknown-linux-musleabihf   # 32-bit Raspberry Pi OS
```

On Windows, `build.cmd` does both.

## License

MIT
