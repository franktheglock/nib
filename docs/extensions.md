# Extensions

An extension is a long-running program that nib starts and talks to. It can add slash commands, tools
the model can call, and keyboard shortcuts. It can react to what the agent does, for example by
blocking or rewriting a tool call or transforming your input. It can also draw UI: dialogs, status-bar
text, widgets around the input, a custom header or footer, and full components of its own. The model
can write extensions too: ask nib for *"an extension that shows the Pi's CPU temperature in the status
bar"*.

Extensions live in `~/.config/nib/extensions/` and, in a trusted project (`/trust`), in
`.nib/extensions/`. Each one is either:

- a file: `name.py`, `name.mjs` / `.js` / `.ts`, `name.sh`, or any executable, or
- a folder with `main.py`, `main.mjs`, `index.mjs`, `index.js`, … inside it.

They start with nib, restart when their files change (or on `/reload`), and stop when nib exits.
`/extensions` lists them with what each one registered. If one crashes, nib shows the end of its
stderr.

## Python

```python
import nib

nib.ui.set_status("temp", "🌡 --")

@nib.command("temp", description="Show the CPU temperature")
def temp(args, ctx):
    c = int(open("/sys/class/thermal/thermal_zone0/temp").read()) / 1000
    ctx.ui.notify(f"CPU {c:.1f} °C", "warning" if c > 70 else "info")

@nib.tool("cpu_temp", description="The CPU temperature in °C", readonly=True)
def cpu_temp(call_id, params, on_update, ctx):
    return str(int(open("/sys/class/thermal/thermal_zone0/temp").read()) / 1000)

@nib.on("tool_call")
def guard(event, ctx):
    cmd = event["input"].get("command", "")
    if event["tool_name"] == "bash" and "rm -rf" in cmd:
        if not ctx.ui.confirm("Allow rm -rf?", cmd):
            return {"block": True, "reason": "The user refused rm -rf."}
```

nib puts its SDK on `PYTHONPATH`, so `import nib` just works. Each request from nib runs on its own
thread, so a handler can block on `ctx.ui.select(...)` and the like. `print()` goes to the log, because
stdout carries the protocol.

## JavaScript / TypeScript

```js
import nib from "nib";

nib.registerCommand("hello", {
  description: "Say hello",
  handler: async (args, ctx) => {
    if (await ctx.ui.confirm("Hello", "Say hello?")) ctx.ui.notify("hello!");
  },
});

nib.on("tool_result", async (event) => {
  if (event.tool_name === "bash" && event.is_error) return { content: event.content + "\n(hint: check the path)" };
});
```

The API follows pi's extension API in camelCase. nib installs the SDK as `node_modules/nib` next to
your extensions. `.ts` files run with plain `node` (22.18 or newer strips the types).

## Other languages

Speak the protocol yourself: newline-delimited JSON on stdin/stdout.

- request: `{"id": 1, "method": "...", "params": {...}}`
- response: `{"id": 1, "result": ...}` or `{"id": 1, "error": {"message": "..."}}`
- notification: `{"method": "...", "params": {...}}`

nib sends `initialize` first with `{width, height, theme, has_ui, mode, cwd, state}`. Reply with any
result. The environment has `NIB_EXTENSION` (the file) and `NIB_SDK` (the SDK folder).

## What nib sends

| Method | Params | Reply |
|---|---|---|
| `initialize` | see above | anything |
| `event` | `{type, ...}`: see Events | for intercepting events, the result below; otherwise a notification |
| `command` | `{name, args}` | when done |
| `tool` | `{name, call_id, input}` | `{content, is_error?, display?: {call?, result?}}` |
| `shortcut` | `{key}` | notification |
| `terminal_input` | `{key, text}` (only while you listen) | `{consume: bool}` within 150 ms |
| `autocomplete` | `{text, cursor}` | `{prefix, items: [{value, label?, description?}]}` or null |
| `component_input` | `{id, key, text}` | notification |
| `resize` | `{width, height}` | notification |
| `theme` | the theme | notification |
| `cancel` | `{id}`: the user interrupted that request | notification |

Keys are named like `ctrl+k`, `alt+enter`, `shift+tab`, `escape`, `up`, `f5`, or the typed character.

## Events

Subscribe with `subscribe {events: [...]}`. The SDKs' `on()` does this for you.

| Event | Data | Your reply can… |
|---|---|---|
| `session_start` | `{reason}` | |
| `session_shutdown` | | (nib waits up to 0.8 s) |
| `input` | `{text, source}` | `{action: "transform", text}` or `{action: "handled"}` |
| `before_agent_start` | `{prompt, system_prompt}` | `{system_prompt}` to replace it for this turn, `{message}` to add context |
| `agent_start` / `agent_end` | `{prompt}` / `{messages, cost}` | |
| `turn_start` / `turn_end` | `{turn_index}` / `{turn_index, text, tool_calls}` | |
| `message_start` / `message_update` / `message_end` | `{role}` / `{delta}` / `{role, text, content}` | |
| `tool_call` | `{tool_name, tool_call_id, input}` | `{block: true, reason}`, `{input}` to change it, `{display: lines}` to draw it |
| `tool_execution_start` / `tool_execution_end` | `{tool_name, tool_call_id, input}` / `{…, content, is_error}` | |
| `tool_result` | `{tool_name, tool_call_id, input, content, is_error}` | `{content}`, `{is_error}`, `{display: lines}` |
| `user_bash` | `{command, cwd}` (a `!command`) | `{output, exit_code}` to run it yourself |
| `session_before_compact` / `session_compact` | `{instructions, messages}` | `{cancel: true}` |
| `model_select` / `thinking_level_select` | `{model, previous}` / `{level}` | |

## What you can ask nib

**Registering:** `register_command {name, description}`, `register_tool {name, description, parameters
(JSON Schema), readonly, prompt_snippet}`, `unregister_tool {name}`, `register_shortcut {key,
description}`, `subscribe {events}`, `add_autocomplete {triggers}`, `listen_input {on}`. Tools that
aren't `readonly` ask for permission like built-in edits do.

**Reading state** (answered immediately, even mid-turn): `get_state`, `is_idle`, `get_context_usage`,
`get_system_prompt`, `get_model`, `get_thinking_level`, `get_active_tools`, `get_all_tools`,
`get_commands`, and `abort` to interrupt the agent.

**Acting** (carried out between turns): `send_user_message {text, deliver_as}`, `send_message {content,
display, deliver_as, trigger_turn}`, `set_model {model}`, `set_thinking_level {level}`, `compact
{instructions}`, `new_session`, `set_active_tools {tools}`, `set_session_name {name}`, `reload`.
`deliver_as: "steer"` delivers mid-turn, right after the current tool call.

**Other:** `tool_update {call_id, text}` streams progress of a running tool. `log {text}` writes to the
log shown if the extension dies.

## UI

Every `ui.*` method, with lines given as strings that may contain ANSI colors:

| Method | Params | Reply |
|---|---|---|
| `ui.notify` | `{message, level: info\|warning\|error}` | |
| `ui.set_status` | `{key, text}` (null removes) | shown in the status bar |
| `ui.set_widget` | `{key, lines, placement: aboveEditor\|belowEditor}` | |
| `ui.set_header` / `ui.set_footer` | `{lines}` (null restores) | the footer replaces the status bar |
| `ui.set_title` | `{title}` | the terminal window title |
| `ui.set_working_message` / `ui.set_working_visible` | `{message}` / `{visible}` | |
| `ui.set_working_indicator` | `{frames, interval_ms}` | the spinner |
| `ui.set_hidden_thinking_label` | `{label}` | |
| `ui.select` | `{title, options: [{label, value, description}], timeout_ms}` | the value, or null |
| `ui.confirm` | `{title, message, timeout_ms}` | true / false |
| `ui.input` | `{title, placeholder, secret, timeout_ms}` | the text, or null |
| `ui.editor` | `{title, text}` | the text, or null (ctrl+s saves) |
| `ui.custom` | `{id, lines, overlay, anchor, width, max_height, margin}` | answered with the value of `ui.custom_done` |
| `ui.custom_update` / `ui.custom_done` | `{id, lines}` / `{id, value}` | |
| `ui.get_editor_text` / `ui.set_editor_text` / `ui.paste_to_editor` | `{text, cursor}` | |
| `ui.get_tools_expanded` / `ui.set_tools_expanded` | `{expanded}` | |
| `ui.append_entry` | `{lines}` | adds lines to the transcript |
| `ui.list_themes` / `ui.get_theme` / `ui.set_theme` | `{name}` | |

A custom component takes over the keyboard while it's open. Its keys arrive as `component_input`, and
ctrl+c always closes it. Inline, it replaces the input box. With `overlay: true`, it floats over the
screen at `anchor` (`center`, `top`, `bottom-right`, …). In the SDKs, `ctx.ui.custom(factory)` takes an
object with `render(width) → lines` and `handle_input(data)` / `handleInput(data)`, and returns what the
component passes to `done(value)`.

Without a UI (`nib -p`), dialogs return their "cancelled" answer: null, or false for `confirm`.

## Themes

The theme maps semantic names to colors: `text`, `accent`, `success`, `error`, `warning`, `info`,
`special`, `dim`, `border`, `selected_fg`, `selected_bg`. Extensions get it with `initialize` and on
every change, including an `ansi` map of ready-made escape codes. `theme.fg("accent", text)` uses that
map. Basic ANSI colors in your output (31–36, 90) are mapped onto the theme, so plain red text follows
the theme's `error` color.

Themes are JSON files in `~/.config/nib/themes/` (`{"colors": {"accent": "#e2b65c", …}}`) and reload as
soon as the file changes. `/theme` picks one with a live preview, and `/theme create` designs one with
the model.
