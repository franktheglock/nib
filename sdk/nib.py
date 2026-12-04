"""nib extension SDK for Python 3.8+. nib puts this module on PYTHONPATH, so extensions can
`import nib` directly:

    import nib

    @nib.command("hello", description="Say hello")
    def hello(args, ctx):
        ctx.ui.notify(f"Hello {args or 'world'}!")

    @nib.on("tool_call")
    def guard(event, ctx):
        if event["tool_name"] == "bash" and "rm -rf" in event["input"].get("command", ""):
            if not ctx.ui.confirm("Dangerous command", event["input"]["command"]):
                return {"block": True, "reason": "The user blocked this command."}

    nib.run()   # optional: keeps the process alive (also happens automatically at exit)

The API follows pi's extension API in snake_case (register_command, register_tool,
register_shortcut, on, ctx.ui.select/confirm/input/editor/notify/set_status/set_widget/
set_footer/set_header/custom…). Each request from nib runs on its own thread, so handlers
can block on dialogs. stdout carries the protocol: print() is redirected to stderr.

Protocol reference: docs/extensions.md in the nib repository.
"""

import atexit
import itertools
import json
import os
import re
import subprocess
import sys
import threading
import unicodedata

_out = sys.stdout
sys.stdout = sys.stderr  # print() goes to the log, not the protocol
_lock = threading.Lock()
_ids = itertools.count(1)
_pending = {}
_handlers = {}
_commands = {}
_tools = {}
_shortcuts = {}
_tool_renderers = {}
_message_renderers = {}
_entry_renderers = {}
_input_listeners = []
_autocomplete = []
_components = {}
_widgets = {}
_footer = [None]
_header = [None]
_statuses = {}
_cancelled = set()
_init_hooks = []
env = {"width": 80, "height": 24, "theme": {"name": "terminal", "colors": {}, "ansi": {}}, "has_ui": False, "mode": "print", "cwd": os.getcwd(), "state": {}}


def _write(msg):
    data = json.dumps(msg) + "\n"
    with _lock:
        _out.write(data)
        _out.flush()


class NibError(Exception):
    pass


def _request(method, params=None, wait=True):
    i = next(_ids)
    ev = threading.Event()
    slot = {"ev": ev}
    _pending[i] = slot
    _write({"id": i, "method": method, "params": params or {}})
    if not wait:
        return slot
    ev.wait()
    if "error" in slot:
        raise NibError(slot["error"])
    return slot.get("result")


def _notify(method, params=None):
    _write({"method": method, "params": params or {}})


# ---------------------------------------------------------------- text helpers

_ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")


def _cw(ch):
    if unicodedata.combining(ch) or unicodedata.category(ch) in ("Cc", "Cf"):
        return 0
    return 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1


def visible_width(s):
    return sum(_cw(c) for c in _ANSI.sub("", str(s)))


def truncate_to_width(s, width, ellipsis="…"):
    s = str(s)
    if visible_width(s) <= width:
        return s
    target = max(0, width - visible_width(ellipsis))
    out, w, i = [], 0, 0
    while i < len(s):
        m = _ANSI.match(s, i)
        if m:
            out.append(m.group(0))
            i = m.end()
            continue
        cw = _cw(s[i])
        if w + cw > target:
            break
        out.append(s[i])
        w += cw
        i += 1
    return "".join(out) + "\x1b[0m" + ellipsis


def wrap_text(s, width):
    lines = []
    for para in str(s).split("\n"):
        line = ""
        for word in para.split(" "):
            cand = f"{line} {word}" if line else word
            if visible_width(cand) > width and line:
                lines.append(line)
                line = word
            else:
                line = cand
        lines.append(line)
    return lines


_ALIASES = {"esc": "escape", "return": "enter", "del": "delete", "pgup": "pageup", "pgdn": "pagedown", " ": "space"}


def _norm_key(k):
    k = str(k).lower()
    if k == " ":
        return "space"
    parts = [p for p in k.split("+") if p]
    last = _ALIASES.get(parts[-1], parts[-1]) if parts else ""
    return "+".join([m for m in ("ctrl", "alt", "shift") if m in parts[:-1]] + [last])


def matches_key(data, key):
    """Whether key data from handle_input is the given key, e.g. matches_key(data, "ctrl+k")."""
    return _norm_key(data) == _norm_key(key)


# ---------------------------------------------------------------- theme

_COLOR_ALIASES = {"muted": "dim", "toolTitle": "accent", "borderAccent": "accent", "thinking": "special", "mdHeading": "info", "mdCode": "info"}


class _Theme:
    @property
    def name(self):
        return env["theme"].get("name")

    @property
    def colors(self):
        return env["theme"].get("colors", {})

    def fg(self, color, text):
        a = env["theme"].get("ansi", {}).get(_COLOR_ALIASES.get(color, color))
        return f"{a}{text}\x1b[39m" if a else str(text)

    def bg(self, color, text):
        a = env["theme"].get("ansi", {}).get(_COLOR_ALIASES.get(color, color))
        return f"{a.replace('[3', '[4', 1).replace('[9', '[10', 1)}{text}\x1b[49m" if a else str(text)

    def bold(self, t):
        return f"\x1b[1m{t}\x1b[22m"

    def dim(self, t):
        return f"\x1b[2m{t}\x1b[22m"

    def italic(self, t):
        return f"\x1b[3m{t}\x1b[23m"

    def underline(self, t):
        return f"\x1b[4m{t}\x1b[24m"

    def strikethrough(self, t):
        return f"\x1b[9m{t}\x1b[29m"


theme = _Theme()


def _lines(v, width):
    if v is None:
        return []
    if isinstance(v, str):
        return v.split("\n")
    if isinstance(v, (list, tuple)):
        return [str(x) for x in v]
    if hasattr(v, "render"):
        return [str(x) for x in v.render(width)]
    if callable(v):
        return _lines(v(width, theme), width)
    return [str(v)]


class Text:
    """A block of text, word-wrapped to the width."""

    def __init__(self, text="", padding_x=0, padding_y=0):
        self.text, self.px, self.py = text, padding_x, padding_y

    def render(self, width):
        pad = " " * self.px
        body = [pad + l for l in wrap_text(self.text, max(1, width - 2 * self.px))]
        return [""] * self.py + body + [""] * self.py


# ---------------------------------------------------------------- ctx.ui

def _rerender():
    for cid, c in list(_components.items()):
        _notify("ui.custom_update", {"id": cid, "lines": c["render"]()})
    for key, w in list(_widgets.items()):
        if not isinstance(w["content"], (list, tuple, str)):
            _send_widget(key)
    if _footer[0] is not None and not isinstance(_footer[0], (list, tuple, str)):
        _notify("ui.set_footer", {"lines": _lines(_footer[0], env["width"])})
    if _header[0] is not None and not isinstance(_header[0], (list, tuple, str)):
        _notify("ui.set_header", {"lines": _lines(_header[0], env["width"])})


def _send_widget(key):
    w = _widgets.get(key)
    if w is None:
        _notify("ui.set_widget", {"key": key, "lines": None})
    else:
        _notify("ui.set_widget", {"key": key, "lines": _lines(w["content"], env["width"]), "placement": w["placement"]})


class _Tui:
    @property
    def width(self):
        return env["width"]

    @property
    def height(self):
        return env["height"]

    def request_render(self):
        _rerender()


tui = _Tui()


class _UI:
    theme = theme

    def select(self, title, options, timeout=None):
        items = [{"label": o, "value": o} if isinstance(o, str) else {"label": o.get("label", str(o.get("value"))), "value": o.get("value", o.get("label")), "description": o.get("description", "")} for o in options]
        return _request("ui.select", {"title": title, "options": items, "timeout_ms": timeout})

    def confirm(self, title, message="", timeout=None):
        return bool(_request("ui.confirm", {"title": title, "message": message, "timeout_ms": timeout}))

    def input(self, title, placeholder="", timeout=None, secret=False):
        return _request("ui.input", {"title": title, "placeholder": placeholder, "timeout_ms": timeout, "secret": secret})

    def editor(self, title, text=""):
        return _request("ui.editor", {"title": title, "text": text})

    def notify(self, message, level="info"):
        _notify("ui.notify", {"message": str(message), "level": level})

    def set_status(self, key, text):
        if text is None:
            _statuses.pop(key, None)
        else:
            _statuses[key] = text
        _notify("ui.set_status", {"key": key, "text": text})

    def set_working_message(self, message=None):
        _notify("ui.set_working_message", {"message": message})

    def set_working_visible(self, visible):
        _notify("ui.set_working_visible", {"visible": bool(visible)})

    def set_working_indicator(self, frames=None, interval_ms=90):
        _notify("ui.set_working_indicator", {"frames": frames, "interval_ms": interval_ms})

    def set_hidden_thinking_label(self, label=None):
        _notify("ui.set_hidden_thinking_label", {"label": label})

    def set_widget(self, key, content, placement="aboveEditor"):
        """content: lines, a string, a component with render(width), or a function (width, theme) -> lines."""
        if content is None:
            _widgets.pop(key, None)
        else:
            _widgets[key] = {"content": content, "placement": placement}
        _send_widget(key)

    def set_footer(self, content):
        _footer[0] = content
        _notify("ui.set_footer", {"lines": None if content is None else _lines(content, env["width"])})

    def set_header(self, content):
        _header[0] = content
        _notify("ui.set_header", {"lines": None if content is None else _lines(content, env["width"])})

    def set_title(self, title):
        _notify("ui.set_title", {"title": title})

    def set_editor_text(self, text, cursor=None):
        _notify("ui.set_editor_text", {"text": text, "cursor": cursor})

    def get_editor_text(self):
        return _request("ui.get_editor_text") or ""

    def paste_to_editor(self, text):
        _notify("ui.paste_to_editor", {"text": text})

    def get_tools_expanded(self):
        return bool(_request("ui.get_tools_expanded"))

    def set_tools_expanded(self, expanded):
        _notify("ui.set_tools_expanded", {"expanded": bool(expanded)})

    def get_all_themes(self):
        return _request("ui.list_themes") or []

    def set_theme(self, name):
        _request("ui.set_theme", {"name": name})

    def get_theme(self):
        return _request("ui.get_theme")

    def on_terminal_input(self, handler):
        """handler(data, key) -> {"consume": True} to swallow the key. Returns an unsubscribe function."""
        _input_listeners.append(handler)
        if len(_input_listeners) == 1:
            _request("listen_input", {"on": True}, wait=False)

        def off():
            _input_listeners.remove(handler)
            if not _input_listeners:
                _request("listen_input", {"on": False}, wait=False)

        return off

    def add_autocomplete_provider(self, get_suggestions, triggers=()):
        """get_suggestions(text_before_cursor) -> {"prefix": str, "items": [{"value", "label", "description"}]} or None."""
        _autocomplete.append(get_suggestions)
        all_triggers = sorted({t for t in triggers} | set(_autocomplete_triggers))
        _autocomplete_triggers.extend(t for t in triggers if t not in _autocomplete_triggers)
        _request("add_autocomplete", {"triggers": all_triggers}, wait=False)

    def custom(self, factory, overlay=False, anchor="center", width=None, max_height=None, margin=1):
        """factory(tui, theme, done) -> component with render(width) and handle_input(data).
        Blocks until the component calls done(value); returns that value."""
        cid = f"c{next(_ids)}"
        finished = threading.Event()
        result = {}

        def done(value=None):
            if finished.is_set():
                return
            result["value"] = value
            finished.set()
            _components.pop(cid, None)
            _notify("ui.custom_done", {"id": cid, "value": value})

        comp = factory(tui, theme, done)
        if finished.is_set():
            return result.get("value")
        w = (lambda: min(env["width"] - 4, width if isinstance(width, int) else 80)) if overlay else (lambda: env["width"])
        _components[cid] = {"component": comp, "render": lambda: _lines(comp, w())}
        v = _request("ui.custom", {"id": cid, "lines": _components[cid]["render"](), "overlay": overlay, "anchor": anchor, "width": width, "max_height": max_height, "margin": margin})
        _components.pop(cid, None)
        return v


_autocomplete_triggers = []
ui = _UI()


class Ctx:
    ui = ui

    def __init__(self, request_id=None):
        self._rid = request_id

    @property
    def cwd(self):
        return env["cwd"]

    @property
    def has_ui(self):
        return env["has_ui"]

    @property
    def mode(self):
        return env["mode"]

    @property
    def cancelled(self):
        """True once nib cancelled this request (the user interrupted)."""
        return self._rid in _cancelled

    def is_idle(self):
        return _request("is_idle")

    def abort(self):
        return _request("abort")

    def get_context_usage(self):
        return _request("get_context_usage")

    def get_system_prompt(self):
        return _request("get_system_prompt")

    def get_state(self):
        return _request("get_state")

    def compact(self, instructions=""):
        return _request("compact", {"instructions": instructions})

    def new_session(self):
        return _request("new_session")

    def reload(self):
        return _request("reload")


# ---------------------------------------------------------------- the API

def on(event, handler=None):
    """Subscribe to an agent event; works as a decorator too. Handlers for input, tool_call,
    tool_result, before_agent_start, user_bash and session_before_compact may return a result."""
    def add(fn):
        if event not in _handlers:
            _handlers[event] = []
            _request("subscribe", {"events": [event]}, wait=False)
        _handlers[event].append(fn)
        return fn
    return add(handler) if handler else add


def register_command(name, handler, description=""):
    name = name.lstrip("/")
    _commands[name] = handler
    _request("register_command", {"name": name, "description": description}, wait=False)


def command(name, description=""):
    def deco(fn):
        register_command(name, fn, description)
        return fn
    return deco


def register_tool(name, execute, description="", parameters=None, readonly=False, prompt_snippet="", render_call=None, render_result=None):
    """execute(call_id, params, on_update, ctx) -> str, or {"content": str, "is_error": bool}."""
    _tools[name] = {"execute": execute, "render_call": render_call, "render_result": render_result}
    _request("register_tool", {"name": name, "description": description, "parameters": parameters or {"type": "object", "properties": {}}, "readonly": readonly, "prompt_snippet": prompt_snippet}, wait=False)


def tool(name, description="", parameters=None, readonly=False):
    def deco(fn):
        register_tool(name, fn, description, parameters, readonly)
        return fn
    return deco


def register_shortcut(key, handler, description=""):
    _shortcuts[_norm_key(key)] = handler
    _request("register_shortcut", {"key": key, "description": description}, wait=False)


def shortcut(key, description=""):
    def deco(fn):
        register_shortcut(key, fn, description)
        return fn
    return deco


def register_tool_renderer(tool_name, render_call=None, render_result=None):
    """Render calls/results of any tool, built-in ones included: render_call(input, theme), render_result(result, theme)."""
    _tool_renderers[tool_name] = (render_call, render_result)
    if render_call:
        on("tool_call", lambda e, c: None)
    if render_result:
        on("tool_result", lambda e, c: None)


def register_message_renderer(custom_type, renderer):
    _message_renderers[custom_type] = renderer


def register_entry_renderer(custom_type, renderer):
    _entry_renderers[custom_type] = renderer


def send_user_message(text, deliver_as="followUp"):
    return _request("send_user_message", {"text": text, "deliver_as": deliver_as})


def send_message(content, custom_type=None, display=True, details=None, deliver_as="followUp", trigger_turn=False):
    r = _message_renderers.get(custom_type)
    lines = None
    if display is False:
        lines = []
    elif r:
        lines = _lines(r({"custom_type": custom_type, "content": content, "details": details}, theme), env["width"])
    return _request("send_message", {"content": content if isinstance(content, str) else json.dumps(content), "display": lines, "deliver_as": deliver_as, "trigger_turn": trigger_turn})


def append_entry(custom_type, data=None):
    r = _entry_renderers.get(custom_type)
    lines = _lines(r({"custom_type": custom_type, "data": data}, theme), env["width"]) if r else [json.dumps(data)]
    _notify("ui.append_entry", {"lines": lines})


def set_model(model):
    return _request("set_model", {"model": model})


def get_thinking_level():
    return _request("get_thinking_level")


def set_thinking_level(level):
    return _request("set_thinking_level", {"level": level})


def get_active_tools():
    return _request("get_active_tools")


def get_all_tools():
    return _request("get_all_tools")


def set_active_tools(names):
    return _request("set_active_tools", {"tools": list(names)})


def set_session_name(name):
    return _request("set_session_name", {"name": name})


def get_commands():
    return _request("get_commands")


def exec(cmd, args=(), cwd=None, timeout=None):
    """Run a program (not through a shell): {"stdout", "stderr", "code"}."""
    try:
        p = subprocess.run([cmd, *args], cwd=cwd or env["cwd"], capture_output=True, text=True, timeout=timeout)
        return {"stdout": p.stdout, "stderr": p.stderr, "code": p.returncode}
    except Exception as e:  # noqa: BLE001
        return {"stdout": "", "stderr": str(e), "code": 1}


def on_init(fn):
    """Run fn(ctx) once nib has started this extension."""
    _init_hooks.append(fn)
    return fn


def log(*a):
    _notify("log", {"text": " ".join(str(x) for x in a)})


# ---------------------------------------------------------------- incoming messages

def _text(content):
    if content is None:
        return ""
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "\n".join(b if isinstance(b, str) else b.get("text", "") for b in content)
    return json.dumps(content)


def _handle(msg):
    i, method, p = msg.get("id"), msg.get("method"), msg.get("params") or {}

    def reply(result=None):
        if i is not None:
            _write({"id": i, "result": result})

    try:
        if method == "initialize":
            env.update(width=p.get("width", 80), height=p.get("height", 24), theme=p.get("theme", env["theme"]), has_ui=p.get("has_ui"), mode=p.get("mode"), cwd=p.get("cwd"), state=p.get("state") or {})
            for f in _init_hooks:
                f(Ctx())
            return reply({"ok": True})
        if method == "event":
            result = None
            ctx = Ctx(i)
            for h in _handlers.get(p.get("type"), []):
                r = h(p, ctx)
                if r:
                    result = {**(result or {}), **r}
                    if p["type"] == "tool_call" and r.get("block"):
                        break
                    if p["type"] == "input" and r.get("action") == "handled":
                        break
                    if p["type"] == "input" and r.get("action") == "transform":
                        p["text"] = r.get("text", p.get("text"))
            rc, rr = _tool_renderers.get(p.get("tool_name"), (None, None))
            if rc and p["type"] == "tool_call" and not (result or {}).get("block"):
                result = {**(result or {}), "display": _lines(rc(p.get("input"), theme), env["width"])}
            if rr and p["type"] == "tool_result":
                result = {**(result or {}), "display": _lines(rr({"content": p.get("content"), "is_error": p.get("is_error")}, theme), env["width"])}
            return reply(result)
        if method == "command":
            _commands[p["name"]](p.get("args", ""), Ctx(i))
            return reply(None)
        if method == "tool":
            t = _tools[p["name"]]
            on_update = lambda u: _notify("tool_update", {"call_id": p.get("call_id"), "text": _text(u.get("content") if isinstance(u, dict) else u)})  # noqa: E731
            err = False
            try:
                res = t["execute"](p.get("call_id"), p.get("input") or {}, on_update, Ctx(i))
            except Exception as e:  # noqa: BLE001
                res, err = str(e), True
            if isinstance(res, dict):
                out = {"content": _text(res.get("content")), "is_error": err or bool(res.get("is_error"))}
            else:
                out = {"content": _text(res), "is_error": err}
            display = {}
            if t["render_call"]:
                display["call"] = _lines(t["render_call"](p.get("input") or {}, theme), env["width"])
            if t["render_result"]:
                display["result"] = _lines(t["render_result"](res, theme), env["width"])
            if display:
                out["display"] = display
            return reply(out)
        if method == "shortcut":
            h = _shortcuts.get(_norm_key(p.get("key", "")))
            if h:
                h(Ctx())
            return reply(None)
        if method == "terminal_input":
            for h in list(_input_listeners):
                r = h(p.get("text") or p.get("key"), p.get("key"))
                if r and r.get("consume"):
                    return reply({"consume": True})
            return reply({"consume": False})
        if method == "autocomplete":
            before = p.get("text", "")[: p.get("cursor", len(p.get("text", "")))]
            for g in _autocomplete:
                r = g(before)
                if r and r.get("items"):
                    return reply({"prefix": r.get("prefix", ""), "items": [{"value": x["value"], "label": x.get("label", x["value"]), "description": x.get("description", "")} for x in r["items"]]})
            return reply(None)
        if method == "component_input":
            c = _components.get(p.get("id"))
            if c:
                key, text = p.get("key", ""), p.get("text", "")
                data = text if text and not key.startswith(("ctrl+", "alt+")) else key
                handle = getattr(c["component"], "handle_input", None) or getattr(c["component"], "handleInput", None)
                if handle:
                    handle(data)
                if p.get("id") in _components:
                    _notify("ui.custom_update", {"id": p["id"], "lines": c["render"]()})
            return
        if method == "resize":
            env["width"], env["height"] = p.get("width", 80), p.get("height", 24)
            return _rerender()
        if method == "theme":
            env["theme"] = p
            return _rerender()
        if method == "cancel":
            _cancelled.add(p.get("id"))
            return
        if i is not None:
            raise NibError(f"unknown method {method}")
    except Exception as e:  # noqa: BLE001
        import traceback
        if i is not None:
            _write({"id": i, "error": {"message": f"{e}\n{traceback.format_exc()}"}})
        else:
            traceback.print_exc()


def _reader():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        if msg.get("method") is None and msg.get("id") is not None:
            slot = _pending.pop(msg["id"], None)
            if slot:
                if msg.get("error"):
                    e = msg["error"]
                    slot["error"] = e.get("message", str(e)) if isinstance(e, dict) else str(e)
                else:
                    slot["result"] = msg.get("result")
                slot["ev"].set()
            continue
        threading.Thread(target=_handle, args=(msg,), daemon=True).start()
    _closed.set()
    os._exit(0)


_closed = threading.Event()


def run():
    """Keep serving requests from nib until it closes the connection (blocks)."""
    _closed.wait()


# The reader starts on import, so blocking calls work even at the top level of a script;
# extensions that register things and reach the end of their script keep serving.
threading.Thread(target=_reader, daemon=True).start()
atexit.register(run)
