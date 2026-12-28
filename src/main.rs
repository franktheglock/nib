//! nib: a tiny multi-provider coding agent for the terminal.

mod agent;
mod config;
mod ext;
mod host;
mod llm;
mod paste;
mod pricing;
mod scratch;
mod serve;
mod session;
mod term;
mod theme;
mod tools;
mod tui;
mod update;
mod usage;
mod mcp;
mod web;

use agent::{Agent, Mode};
use config::Config;
use session::Session;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub static INTERRUPT: AtomicBool = AtomicBool::new(false);

const HELP: &str = "nib — a tiny coding agent

USAGE:
    nib [OPTIONS] [PROMPT]
    nib update            Update nib to the latest release

OPTIONS:
    -p, --print           Run PROMPT non-interactively, print the answer, exit
    -m, --model SPEC      Model as provider:model (e.g. anthropic:claude-opus-5-5, llamacpp:Qwen3.8-27B)
    -e, --effort LEVEL    Reasoning effort: low | medium | high | xhigh | max
    -c, --continue        Continue the most recent conversation in this directory
    -r, --resume          Pick a conversation to resume
        --auto-edit       Auto-approve file edits inside the project
    -y, --yolo            Start in yolo mode: never ask for permission (careful!)
        --auto            Start in auto mode: a model approves safe tool calls, asks you about the rest
        --serve [ADDR]    Serve a web UI on the LAN instead of the terminal UI (default 0.0.0.0:7777;
                          a bare port like 8080 works too). Prints a link with an access token.
    -h, --help            Show this help
    -V, --version         Show the version

In the app: /login adds API keys, /connect adds a llama.cpp/Ollama server, /model switches models,
/help lists everything else.

ENVIRONMENT:
    ANTHROPIC_API_KEY, OPENAI_API_KEY, OPENROUTER_API_KEY, GEMINI_API_KEY, GROQ_API_KEY,
    DEEPSEEK_API_KEY, XAI_API_KEY, MISTRAL_API_KEY   provider keys (or use /login)
    NIB_MODEL      default model (provider:model)
    Config: ~/.config/nib/config.json · Global instructions: ~/.config/nib/AGENTS.md
";

struct Args {
    prompt: Option<String>,
    print: bool,
    model: Option<String>,
    effort: Option<String>,
    cont: bool,
    resume: bool,
    mode: Option<Mode>,
    serve: Option<String>,
}

fn parse_args() -> Args {
    let mut a = Args { prompt: None, print: false, model: None, effort: None, cont: false, resume: false, mode: None, serve: None };
    let mut it = std::env::args().skip(1).peekable();
    let mut words = vec![];
    while let Some(x) = it.next() {
        match x.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("nib {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-p" | "--print" => a.print = true,
            "-m" | "--model" => a.model = it.next(),
            "-e" | "--effort" => a.effort = it.next(),
            "-c" | "--continue" => a.cont = true,
            "-r" | "--resume" => a.resume = true,
            "-y" | "--yolo" | "--dangerously-skip-permissions" => a.mode = Some(Mode::Yolo),
            "--auto-edit" => a.mode = Some(Mode::Edits),
            "--auto" => a.mode = Some(Mode::Auto),
            "--serve" => {
                let mut addr = "0.0.0.0:7777".to_string();
                if let Some(n) = it.peek().cloned() {
                    let port = |p: &str| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit());
                    if port(&n) {
                        addr = format!("0.0.0.0:{n}");
                        it.next();
                    } else if n.rsplit_once(':').is_some_and(|(_, p)| port(p)) {
                        addr = n;
                        it.next();
                    }
                }
                a.serve = Some(addr);
            }
            s if s.starts_with("--serve=") => a.serve = Some(s["--serve=".len()..].to_string()),
            s if s.starts_with('-') && s.len() > 1 => {
                eprintln!("unknown option {s} (try --help)");
                std::process::exit(2);
            }
            _ => words.push(x),
        }
    }
    if words.len() == 1 && words[0] == "update" {
        std::process::exit(self_update());
    }
    if !words.is_empty() {
        a.prompt = Some(words.join(" "));
    }
    a
}

/// `nib update`
fn self_update() -> i32 {
    match update::run(&mut |s| term::note(&s)) {
        Ok(Some(tag)) => {
            println!("Updated nib {} → {tag}.", update::VERSION);
            0
        }
        Ok(None) => {
            println!("nib {} is the latest version.", update::VERSION);
            0
        }
        Err(e) => {
            term::error(&format!("update failed: {e}"));
            1
        }
    }
}

fn main() {
    update::cleanup();
    let args = parse_args();
    let serving = args.serve.is_some();
    let _ = ctrlc::set_handler(move || {
        INTERRUPT.store(true, Ordering::Relaxed);
        if serving {
            serve::QUIT.store(true, Ordering::Relaxed);
        }
    });
    let cfg = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            term::error(&e);
            std::process::exit(1);
        }
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cwd_s = cwd.display().to_string();

    // Piped stdin becomes part of the prompt and implies --print.
    let mut prompt = args.prompt.clone();
    let mut print = args.print;
    if !serving && !std::io::stdin().is_terminal() {
        let mut s = String::new();
        let _ = std::io::stdin().read_to_string(&mut s);
        if !s.trim().is_empty() {
            prompt = Some(match prompt {
                Some(p) => format!("{p}\n\n<stdin>\n{s}\n</stdin>"),
                None => s,
            });
        }
        print = true;
    }
    if !serving && !print && !std::io::stdout().is_terminal() {
        print = true;
    }

    let continued = if args.cont { session::list(&cwd_s).first().and_then(|m| Session::load(&m.id).ok()) } else { None };
    let (provider, model) = match args.model.as_deref().or(continued.as_ref().map(|s| s.model.as_str()).filter(|m| !m.is_empty())) {
        Some(spec) => match cfg.resolve(spec, None) {
            Ok(x) => x,
            Err(e) => {
                term::error(&e);
                std::process::exit(1);
            }
        },
        None => cfg.default_model(),
    };
    let mode = args.mode.or_else(|| cfg.mode.as_deref().and_then(Mode::parse)).unwrap_or(Mode::Ask);
    let mode = Arc::new(AtomicU8::new(mode as u8));
    let effort_name = args.effort.clone().or(cfg.effort.clone()).unwrap_or_else(|| "high".into());
    if !agent::EFFORTS.contains(&effort_name.as_str()) {
        term::error("effort must be low, medium, high, xhigh or max");
        std::process::exit(2);
    }
    let effort = Arc::new(AtomicU8::new(agent::effort_index(&effort_name)));
    let spec = format!("{}:{}", provider.name, model);
    let mut agent = Agent {
        allow: cfg.allow.clone(),
        show_thinking: cfg.show_thinking && !print,
        provider,
        model,
        effort: effort.clone(),
        autocompact: cfg.autocompact,
        mode: mode.clone(),
        system: String::new(),
        base_system: agent::system_prompt(&cwd),
        tools: vec![],
        ext: Default::default(),
        inbox: None,
        deferred: Default::default(),
        host_ver: 0,
        active_tools: None,
        session_name: String::new(),
        idle: true,
        session: Session::new(&cwd_s, &spec),
        last_usage: Default::default(),
        pending: vec![],
        images: vec![],
        emit: agent::plain_emitter(),
        model_ctx: None,
        ctx_cache: vec![],
        price: Default::default(),
        unpriced: 0,
        judge_price: None,
        suggest_due: false,
        cwd: cwd.clone(),
        cfg,
    };

    if let Some(t) = agent.cfg.theme.clone() {
        if let Err(e) = theme::set(&t) {
            term::warn(&format!("theme {t}: {e}"));
        }
    }
    agent.ext = ext::load(&agent.cwd);
    let host = host::get();
    tui::TITLE.store(agent.cfg.terminal_title, Ordering::Relaxed);

    if print {
        term::PRINT_MODE.store(true, Ordering::Relaxed);
        if let Some(s) = continued {
            agent.session = s;
        }
        scratch::open(&agent.session.id);
        let Some(p) = prompt else {
            term::error("nothing to do: give a prompt (nib -p \"...\")");
            std::process::exit(2);
        };
        host.start_all(&ext::extension_dirs(&agent.cwd));
        agent.start_mcp();
        mcp::get().wait_ready(Duration::from_secs(60));
        agent.refresh_tools();
        host.emit("session_start", serde_json::json!({"reason": "startup"}));
        agent.refresh_ctx();
        agent.handle(&p);
        scratch::close();
        host.stop_all();
        mcp::get().stop_all();
        return;
    }

    scratch::open(&agent.session.id);
    std::thread::spawn(scratch::clean);
    // Interactive: the agent runs on its own thread and talks to the TUI over channels.
    let (ev_tx, ev_rx) = mpsc::channel();
    host.set_ui(Some(ev_tx.clone()));
    mcp::get().set_ui(Some(ev_tx.clone()));
    if agent.cfg.update_check {
        // once a day, quietly: is there a newer nib?
        let tx = ev_tx.clone();
        std::thread::spawn(move || {
            if let Some(tag) = update::check_daily() {
                let _ = tx.send(agent::Ev::Note(agent::Level::Info, format!("nib {tag} is out (you have {}) · /update to install it", update::VERSION)));
            }
        });
    }
    agent.emit = Box::new(move |ev| {
        let _ = ev_tx.send(ev);
    });
    let (cmd_tx, cmd_rx) = mpsc::channel::<host::In>();
    host.set_inbox(Some(cmd_tx.clone()));
    let resume_id = continued.map(|s| s.id);
    let pick_resume = args.resume;
    let worker = std::thread::spawn(move || {
        agent.inbox = Some(cmd_rx);
        host.start_all(&ext::extension_dirs(&agent.cwd));
        // starting them can add files (the JS SDK under node_modules/): don't treat that as a change
        agent.ext.stamp = ext::stamp(&agent.cwd);
        host.emit("session_start", serde_json::json!({"reason": "startup"}));
        agent.welcome();
        agent.start_mcp();
        if let Some(id) = resume_id {
            agent.handle(&format!("/resume {id}"));
        } else if pick_resume {
            agent.handle("/resume");
        }
        if let Some(p) = prompt {
            agent.handle(&p);
        }
        while let Some(i) = agent.next_input() {
            agent.handle_in(i);
        }
        agent.session.save();
        (agent.session.id.clone(), agent.session.messages.len())
    });
    if let Some(addr) = &args.serve {
        if let Err(e) = serve::run(addr, ev_rx, cmd_tx, mode, effort) {
            term::error(&format!("can't serve on {addr}: {e}"));
        }
    } else if let Err(e) = tui::run(ev_rx, cmd_tx, mode, effort, cwd) {
        term::error(&format!("terminal error: {e}"));
    }
    INTERRUPT.store(true, Ordering::Relaxed);
    host.set_ui(None);
    host.set_inbox(None);
    host.stop_all();
    mcp::get().set_ui(None);
    mcp::get().stop_all();
    let t0 = Instant::now();
    while !worker.is_finished() && t0.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    if worker.is_finished() {
        if let Ok((id, n)) = worker.join() {
            if n > 0 {
                term::note(&format!("Saved. Resume with: nib -c   ({id})"));
            }
        }
    }
    scratch::close();
    std::process::exit(0);
}
