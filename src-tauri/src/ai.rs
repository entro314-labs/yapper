//! The assistant tier: draft posts from context you already have.
//!
//! Three backends, one verb. Windbag does not ship an API key, a gateway or a
//! model catalogue — it borrows an assistant the user already has:
//!
//!   * **Apple Intelligence** — on-device, keyless, offline, free. Through
//!     `tauri-plugin-apple-intelligence`'s Rust API, so this file is the only
//!     place any of it appears.
//!   * **Claude Code** (`claude -p`) and **Codex** (`codex exec`) — the CLIs on
//!     the user's PATH, invoked one-shot with the prompt on stdin. The pattern
//!     is release-kit's: a table of tools, each a command that reads a prompt
//!     and writes text, with every failure mode collapsing to one error rather
//!     than to a half-answer.
//!
//! **Off by default.** An assistant panel that errors on first click because
//! nothing is configured is worse than one you opted into, so `ai_backend` is
//! `off` until Settings says otherwise and the surfaces stay hidden.
//!
//! **The assistant never schedules anything.** It returns drafts; they land in
//! the composer, where the same validation and the same human click that guard
//! every other post still apply. Full agency lives in the MCP server, where an
//! agent host shows each tool call to the person running it.

use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use crate::error::{AppError, Result};

/// How long a draft may take before it is abandoned. Matches release-kit: long
/// enough for a reasoning model on a cold start, short enough that a wedged CLI
/// does not hold the UI open indefinitely.
const TIMEOUT: Duration = Duration::from_secs(180);

pub const META_BACKEND: &str = "ai_backend";
pub const META_MODEL: &str = "ai_model";
pub const META_EFFORT: &str = "ai_effort";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Off,
    Apple,
    Claude,
    Codex,
}

impl Backend {
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some("apple") => Self::Apple,
            Some("claude") => Self::Claude,
            Some("codex") => Self::Codex,
            _ => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Apple => "apple",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Apple => "Apple Intelligence",
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }
}

/// Whether a backend can be used right now, and why not when it cannot.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Availability {
    pub backend: Backend,
    pub label: &'static str,
    pub available: bool,
    /// The framework's or the tool's own words. Shown verbatim in Settings — an
    /// assistant that is "unavailable" with no reason is unfixable.
    pub reason: String,
}

/// What the assistant is asked for. Everything is plain text: none of the three
/// backends shares a message format, so the one thing they can all take is a
/// prompt.
pub struct DraftRequest {
    /// The material to write from: notes, a pasted brief, a link.
    pub context: String,
    /// What to do with it.
    pub instructions: String,
    /// The destinations the drafts must fit, as `("Bluesky", 300)` pairs. Sent
    /// so the model writes to the limit rather than being cut to it afterwards.
    pub destinations: Vec<(String, usize)>,
    /// How many variants to return.
    pub count: usize,
}

/// One draft the assistant produced.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Suggestion {
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// One line on why this angle — what makes three variants a choice rather
    /// than three rolls of the same dice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
}

// ─── The CLI table ──────────────────────────────────────────────────────────

/// One command-line assistant. Supporting another harness is one row here.
struct Cli {
    command: &'static str,
    args: &'static [&'static str],
    probe: &'static [&'static str],
    model_flag: &'static str,
    effort_flag: &'static [&'static str],
    /// Tools whose stdout carries session scaffolding (MCP notices, hook logs)
    /// hand the answer back through a file instead.
    uses_output_file: bool,
}

// Both CLIs run with no tools at all. The material is the user's notes, which
// can carry text written by someone else (a pasted thread, a link's preview),
// and a draft is written straight back into the app: a model that can read
// files, fetch URLs or call a connector turns a prompt injection in a note into
// a draft carrying the contents of ~/.ssh. Each flag below was checked against
// the installed CLI's `--help` and a live session's reported tool list.

const CLAUDE: Cli = Cli {
    command: "claude",
    // Checked against Claude Code 2.1.283. `--restricted` alone still left the
    // file tools (Read, Write, Edit, Glob, Grep), WebSearch and every MCP server
    // including claude.ai connectors; with the two flags after it the session
    // reports `tools: []` and `mcp_servers: []`.
    //   * `--restricted` ignores user, project and local settings files — the
    //     hooks they declare included.
    //   * `--no-session-persistence` keeps a drafting turn out of their history.
    //   * `--tools ""` removes every built-in tool.
    //   * `--strict-mcp-config` loads MCP servers only from `--mcp-config`,
    //     which is never passed, so none.
    // Deliberately NOT `--bare`: it forces ANTHROPIC_API_KEY auth and would
    // break every user signed in with a subscription.
    args: &[
        "-p",
        "--restricted",
        "--no-session-persistence",
        "--tools",
        "",
        "--strict-mcp-config",
    ],
    probe: &["--version"],
    model_flag: "--model",
    effort_flag: &["--effort"],
    uses_output_file: false,
};

const CODEX: Cli = Cli {
    command: "codex",
    // Checked against codex-cli 0.157.1. `codex exec` otherwise boots the
    // user's whole session: config.toml's MCP servers and notify hook, plugins,
    // hooks, memories, apps, a shell, a code-mode runtime, image viewing and web
    // search. With all of this the model reports no shell and no file access,
    // and a call to `exec` fails closed.
    //   * config.toml IS read, by decision: it is where a custom model provider
    //     (Azure, a local model) and the user's default model live, and
    //     dropping it with `--ignore-user-config` broke drafting for anyone who
    //     relies on one. The cost is that its `[mcp_servers]` load too —
    //     `-c mcp_servers={}` merges into them rather than replacing them — so
    //     a model drafting here can reach whatever MCP servers the user gave
    //     Codex. Claude, by contrast, runs with none (above).
    //   * `-c notify=[]` silences config.toml's notify hook, which would
    //     otherwise run the user's program after every draft.
    //   * `--ephemeral` keeps the turn out of their session history.
    //   * `--sandbox read-only` backstops anything that still executes.
    //   * `--disable` turns off features on by default: `plugins`, `apps`
    //     (connectors), `hooks`, `memories`, `shell_tool` and `unified_exec`
    //     (commands), `code_mode_host` (the `exec` code runtime), `view_image`
    //     (reads local images), `browser_use`, `computer_use` and
    //     `image_generation`.
    //   * `web_search="disabled"` turns off the hosted search tool.
    // An unknown feature is a hard error ("Unknown feature flag"), so a codex
    // too old for one of these fails the draft with that message rather than
    // drafting with tools. Codex keeps removed features in its table, so a
    // newer one keeps accepting them.
    args: &[
        "exec",
        "--skip-git-repo-check",
        "--ephemeral",
        "--sandbox",
        "read-only",
        "--disable",
        "plugins",
        "--disable",
        "apps",
        "--disable",
        "hooks",
        "--disable",
        "memories",
        "--disable",
        "shell_tool",
        "--disable",
        "unified_exec",
        "--disable",
        "code_mode_host",
        "--disable",
        "view_image",
        "--disable",
        "browser_use",
        "--disable",
        "computer_use",
        "--disable",
        "image_generation",
        "-c",
        "web_search=\"disabled\"",
        "-c",
        "notify=[]",
    ],
    probe: &["--version"],
    model_flag: "-m",
    effort_flag: &["-c", "model_reasoning_effort"],
    uses_output_file: true,
};

fn cli_for(backend: Backend) -> Option<Cli> {
    match backend {
        Backend::Claude => Some(CLAUDE),
        Backend::Codex => Some(CODEX),
        _ => None,
    }
}

// ─── Availability ───────────────────────────────────────────────────────────

pub fn availability(app: &AppHandle, backend: Backend) -> Availability {
    let (available, reason) = match backend {
        Backend::Off => (false, "The assistant is switched off.".to_string()),
        Backend::Apple => apple_availability(app),
        Backend::Claude | Backend::Codex => {
            let cli = cli_for(backend).unwrap_or(CLAUDE);
            match probe(&cli) {
                Some(version) => (true, version),
                None => (
                    false,
                    format!(
                        "`{}` is not on Windbag's PATH, or it is not signed in.",
                        cli.command
                    ),
                ),
            }
        }
    };
    Availability {
        backend,
        label: backend.label(),
        available,
        reason,
    }
}

/// Every backend's availability at once, for the Settings picker.
pub fn all_availability(app: &AppHandle) -> Vec<Availability> {
    [Backend::Apple, Backend::Claude, Backend::Codex]
        .into_iter()
        .map(|backend| availability(app, backend))
        .collect()
}

#[cfg(target_os = "macos")]
fn apple_availability(app: &AppHandle) -> (bool, String) {
    use tauri_plugin_apple_intelligence::AppleIntelligenceExt;

    match app.apple_intelligence().check_availability() {
        Ok(status) => (
            status.available,
            if status.available {
                "Apple's on-device model is ready.".to_string()
            } else {
                status.reason
            },
        ),
        Err(err) => (false, format!("Apple Intelligence is unavailable: {err}")),
    }
}

#[cfg(not(target_os = "macos"))]
fn apple_availability(_app: &AppHandle) -> (bool, String) {
    (
        false,
        "Apple Intelligence needs macOS on Apple silicon.".to_string(),
    )
}

/// How long `--version` may take. Both CLIs answer in well under a second; a
/// probe past this is a broken install, and Settings must not hang on it.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// A version probe that answers is the only reliable "installed and runnable"
/// signal — a `which` hit can still be a broken shim.
fn probe(cli: &Cli) -> Option<String> {
    let mut command = cli_command(cli.command);
    command.args(cli.probe);
    let output = run_with_timeout(command, &[], PROBE_TIMEOUT).ok()??.output;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Some(if version.is_empty() {
        cli.command.to_string()
    } else {
        version
    })
}

// ─── Finding the CLIs ───────────────────────────────────────────────────────

/// How long the login shell may take to report its PATH. Generous — an rc file
/// that loads nvm, pyenv and a prompt theme takes seconds — but bounded, since
/// an rc file can also wait on input it will never get.
#[cfg(not(windows))]
const SHELL_TIMEOUT: Duration = Duration::from_secs(10);

/// Brackets the PATH in the shell's output. Login and interactive shells print
/// whatever their rc files print (a "Last login" line, a fortune, job-control
/// warnings with no terminal); only what sits between two of these is PATH.
#[cfg(not(windows))]
const PATH_SENTINEL: &str = "__WINDBAG_PATH__";

/// A command for one assistant CLI, found and run with [`cli_path`].
///
/// PATH is set on the child rather than resolved to an absolute program path
/// because the child needs it too: an npm-installed `codex` is a
/// `#!/usr/bin/env node` script, and `env` searches the PATH it inherits. On
/// Unix, std searches a PATH set on the command when it looks up the program.
fn cli_command(program: &str) -> Command {
    let mut command = Command::new(program);
    if let Some(path) = cli_path() {
        command.env("PATH", path);
    }
    command
}

/// The PATH the assistant CLIs live on, or `None` to inherit Windbag's own.
///
/// An app launched from Finder, the Dock or at login inherits launchd's PATH,
/// `/usr/bin:/bin:/usr/sbin:/sbin` — none of the places `claude` and `codex`
/// install to (`~/.local/bin`, Homebrew, npm's prefix). The user's login
/// shell knows them, so it is asked once and the answer kept for the session.
/// Nothing is written to Windbag's own environment: the rest of the process
/// has no business running things from the user's PATH.
#[cfg(not(windows))]
fn cli_path() -> Option<&'static std::ffi::OsStr> {
    static PATH: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let Some(shell) = std::env::var_os("SHELL").filter(|shell| !shell.is_empty()) else {
            log::warn!("SHELL is unset; the assistant CLIs are looked up on the inherited PATH");
            return None;
        };
        let path = login_shell_path(&shell);
        if path.is_none() {
            log::warn!(
                "{} did not report a PATH; the assistant CLIs are looked up on the inherited PATH",
                shell.to_string_lossy()
            );
        }
        path
    })
    .as_deref()
}

/// Windows GUI apps inherit the user's full PATH from the registry, so there is
/// nothing to resolve.
#[cfg(windows)]
fn cli_path() -> Option<&'static std::ffi::OsStr> {
    None
}

/// Asks `shell`, started as a login and interactive shell so both its profile
/// and its rc file run, for its PATH. `None` when it fails, hangs or prints
/// no bracketed PATH — `csh` and `nu` reject the invocation, for instance.
#[cfg(not(windows))]
fn login_shell_path(shell: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
    let mut command = Command::new(shell);
    command.args([
        "-l",
        "-i",
        "-c",
        &format!(r#"printf '%s%s%s' {PATH_SENTINEL} "$PATH" {PATH_SENTINEL}"#),
    ]);
    if let Some(home) = dirs::home_dir() {
        command.current_dir(home);
    }
    let finished = match run_with_timeout(command, b"", SHELL_TIMEOUT) {
        Ok(Some(finished)) => finished,
        Ok(None) => {
            log::warn!("the login shell did not answer within {SHELL_TIMEOUT:?}");
            return None;
        }
        Err(err) => {
            log::warn!("could not start the login shell: {err}");
            return None;
        }
    };
    parse_login_path(&String::from_utf8_lossy(&finished.output.stdout))
        .map(std::ffi::OsString::from)
}

/// The PATH between the first two sentinels, when there is a non-blank one.
#[cfg(not(windows))]
fn parse_login_path(output: &str) -> Option<String> {
    let (_, rest) = output.split_once(PATH_SENTINEL)?;
    let (path, _) = rest.split_once(PATH_SENTINEL)?;
    let path = path.trim();
    (!path.is_empty()).then(|| path.to_string())
}

// ─── Drafting ───────────────────────────────────────────────────────────────

/// Asks the configured backend for `request.count` drafts.
///
/// Returns whatever the model produced, parsed out of its answer. A backend that
/// is missing, unauthenticated, over quota or slow all arrive here as one error
/// carrying the tool's own last words — see [`run_cli`].
pub fn suggest(
    app: &AppHandle,
    backend: Backend,
    model: Option<&str>,
    effort: Option<&str>,
    request: &DraftRequest,
) -> Result<Vec<Suggestion>> {
    if backend == Backend::Off {
        return Err(AppError::InvalidInput(
            "No assistant is configured. Pick one in Settings → Assistant.".into(),
        ));
    }

    let prompt = build_prompt(request);
    let answer = match backend {
        Backend::Apple => run_apple(app, &prompt)?,
        Backend::Claude | Backend::Codex => {
            let cli = cli_for(backend).ok_or_else(|| {
                AppError::Internal("No command is registered for this assistant.".into())
            })?;
            run_cli(&cli, &prompt, model, effort)?
        }
        Backend::Off => unreachable!("guarded above"),
    };

    parse_suggestions(&answer).map_err(|reason| {
        AppError::Platform(format!(
            "{} answered, but {reason}. Try again, or a different assistant.",
            backend.label()
        ))
    })
}

/// The prompt. One string for all three backends: none of them shares a message
/// format, and a prompt that reads well to a person reads well to all of them.
fn build_prompt(request: &DraftRequest) -> String {
    let mut prompt = String::new();
    prompt.push_str(
        "You are drafting social media posts. Write in the voice of the material you are \
         given — do not add enthusiasm, hashtags or emoji that are not already there.\n\n",
    );

    if !request.destinations.is_empty() {
        prompt.push_str("These are the destinations and their hard character limits:\n");
        for (name, limit) in &request.destinations {
            let _ = writeln!(prompt, "- {name}: {limit} characters");
        }
        // The tightest limit, stated as one number, because a model given five
        // limits writes to the loosest and the post is then rejected.
        if let Some(tightest) = request.destinations.iter().map(|(_, limit)| *limit).min() {
            let _ = writeln!(
                prompt,
                "\nEvery draft MUST be at most {tightest} characters so it fits all of them."
            );
        }
        prompt.push('\n');
    }

    prompt.push_str("--- MATERIAL ---\n");
    prompt.push_str(request.context.trim());
    prompt.push_str("\n--- END MATERIAL ---\n\n");

    if !request.instructions.trim().is_empty() {
        prompt.push_str(request.instructions.trim());
        prompt.push_str("\n\n");
    }

    let _ = writeln!(
        prompt,
        "Write {} DIFFERENT drafts — different angles on the material, not rewordings of \
         one another.\n\n\
         Reply with ONLY a JSON array, no prose before or after, no code fence:\n\
         [{{\"body\": \"the post text\", \"rationale\": \"one short line on the angle\"}}]",
        request.count.clamp(1, 5)
    );
    prompt
}

#[cfg(target_os = "macos")]
fn run_apple(app: &AppHandle, prompt: &str) -> Result<String> {
    use tauri_plugin_apple_intelligence::{
        AppleAIGenerateRequest, AppleAIMessage, AppleIntelligenceExt,
    };

    let request = AppleAIGenerateRequest {
        messages: vec![AppleAIMessage {
            role: "user".into(),
            content: Some(prompt.to_string()),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            images: None,
        }],
        tools: None,
        // Guided generation is deliberately not used: it has documented gaps
        // (properties a schema declares that the guide cannot carry are dropped)
        // and the text path has to work anyway for the two CLI backends. One
        // parser for all three beats a second shape that can rot on its own.
        schema: None,
        model: Some("on-device".into()),
        reasoning_level: None,
        temperature: Some(0.8),
        max_tokens: None,
        top_p: None,
        top_k: None,
        seed: None,
        tool_choice: None,
        stop_after_tool_calls: None,
    };

    let result = app
        .apple_intelligence()
        .generate(request)
        .map_err(|err| AppError::Platform(format!("Apple Intelligence: {err}")))?;
    Ok(result.text)
}

#[cfg(not(target_os = "macos"))]
fn run_apple(_app: &AppHandle, _prompt: &str) -> Result<String> {
    Err(AppError::InvalidInput(
        "Apple Intelligence needs macOS on Apple silicon.".into(),
    ))
}

/// Runs one CLI with the prompt on stdin.
///
/// `std::process::Command` has no timeout, so [`run_with_timeout`] enforces
/// one. Without it, a CLI waiting on an auth prompt it can never receive would
/// hold the request forever.
///
/// It runs in an empty directory made for this one draft. Inheriting the app's
/// working directory would put it in `/` for a bundled app, or in this
/// repository during development: places whose project config the CLI would
/// pick up, and whose path it describes to the model.
fn run_cli(cli: &Cli, prompt: &str, model: Option<&str>, effort: Option<&str>) -> Result<String> {
    let scratch = Scratch::new()
        .map_err(|e| AppError::Internal(format!("Could not make a scratch directory: {e}")))?;
    let answer_file = cli.uses_output_file.then(|| scratch.0.join("answer.md"));
    let args = build_args(cli, model, effort, answer_file.as_deref());

    let mut command = cli_command(cli.command);
    command.args(&args).current_dir(&scratch.0);
    let finished = run_with_timeout(command, prompt.as_bytes(), TIMEOUT)
        .map_err(|err| {
            AppError::InvalidInput(format!(
                "Could not run `{}` ({err}). Install it, or pick a different assistant \
                 in Settings.",
                cli.command
            ))
        })?
        .ok_or_else(|| {
            AppError::Platform(format!(
                "`{}` did not answer within {} seconds.",
                cli.command,
                TIMEOUT.as_secs()
            ))
        })?;
    check_finished(cli.command, &finished)?;

    match &answer_file {
        Some(path) => std::fs::read_to_string(path).map_err(|err| {
            AppError::Platform(format!(
                "`{}` finished without writing an answer: {err}",
                cli.command
            ))
        }),
        None => Ok(String::from_utf8_lossy(&finished.output.stdout).to_string()),
    }
}

/// The full argv for one draft: the table row, then the user's model and
/// effort, then where codex should write its answer.
fn build_args(
    cli: &Cli,
    model: Option<&str>,
    effort: Option<&str>,
    answer_file: Option<&Path>,
) -> Vec<String> {
    let mut args: Vec<String> = cli.args.iter().map(|arg| (*arg).to_string()).collect();
    if let Some(model) = model.filter(|value| !value.trim().is_empty()) {
        args.push(cli.model_flag.to_string());
        args.push(model.to_string());
    }
    if let Some(effort) = effort.filter(|value| !value.trim().is_empty()) {
        match cli.effort_flag {
            // codex takes it as a config override: `-c model_reasoning_effort="high"`.
            [flag, key] => {
                args.push((*flag).to_string());
                args.push(format!("{key}=\"{effort}\""));
            }
            [flag] => {
                args.push((*flag).to_string());
                args.push(effort.to_string());
            }
            _ => {}
        }
    }
    if let Some(path) = answer_file {
        args.push("--output-last-message".to_string());
        args.push(path.to_string_lossy().to_string());
    }
    args
}

/// A directory that exists for one draft and is removed with it. Numbered, not
/// just per-process: two drafts in flight at once must not share codex's
/// answer file.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "windbag-draft-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            log::warn!(
                "could not remove the draft scratch directory {}: {err}",
                self.0.display()
            );
        }
    }
}

/// Whether a CLI that exited in time produced an answer worth reading.
///
/// A non-zero exit reports the tool's own last words, even when handing it the
/// prompt also failed: a CLI that quits before reading stdin (not signed in,
/// unknown flag) breaks the pipe as a side effect, and "broken pipe" tells the
/// user nothing the CLI's message does not. A zero exit with the prompt only
/// partly delivered is refused — that answer is to a question nobody asked.
fn check_finished(command: &str, finished: &Finished) -> Result<()> {
    if !finished.output.status.success() {
        let stderr = String::from_utf8_lossy(&finished.output.stderr);
        return Err(AppError::Platform(format!(
            "`{command}` failed: {}",
            last_meaningful_line(&stderr)
        )));
    }
    if let Err(err) = &finished.input {
        return Err(AppError::Platform(format!(
            "`{command}` exited before reading the whole prompt: {err}"
        )));
    }
    Ok(())
}

/// How often [`run_with_timeout`] looks at the child. Short enough that a fast
/// answer is not held back noticeably, long enough to cost nothing over 180 s.
const POLL: Duration = Duration::from_millis(50);

/// A child that exited within its deadline, with everything it wrote.
struct Finished {
    output: Output,
    /// Whether all of the input reached the child's stdin.
    input: std::io::Result<()>,
}

/// Runs `command` with `input` on stdin, killing it at the deadline.
///
/// `Ok(None)` means the deadline passed. The child is then killed and reaped
/// here rather than orphaned — a CLI waiting on an auth prompt it can never
/// receive would otherwise sit in the process table until logout.
///
/// Every blocking pipe operation runs on its own thread and is waited on only
/// until the deadline. Writing the prompt blocks for good when a child never
/// reads it and the prompt outgrows the pipe buffer; reading blocks until every
/// holder of the write end is gone, and a process the CLI started can inherit
/// stdout and outlive it. Neither may hold the request open. Only the direct
/// child is killed: its descendants would need a process-group signal, which
/// takes `unsafe` libc calls this crate does not make, so a descendant that
/// keeps a pipe open leaves its reader thread parked until it exits.
fn run_with_timeout(
    mut command: Command,
    input: &[u8],
    timeout: Duration,
) -> std::io::Result<Option<Finished>> {
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let written = child.stdin.take().map(|mut stdin| {
        let input = input.to_vec();
        // Dropping `stdin` when the write ends closes the pipe: the EOF that
        // tells the CLI the prompt is complete.
        in_background(move || stdin.write_all(&input))
    });
    let stdout = child
        .stdout
        .take()
        .map(|pipe| in_background(move || read_all(pipe)));
    let stderr = child
        .stderr
        .take()
        .map(|pipe| in_background(move || read_all(pipe)));

    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let now = Instant::now();
        if now >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(POLL.min(deadline - now));
    };

    let mut captured = [Vec::new(), Vec::new()];
    for (slot, pipe) in captured.iter_mut().zip([stdout, stderr]) {
        let Some(pipe) = pipe else { continue };
        match pipe.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(bytes) => *slot = bytes?,
            Err(_) => return Ok(None),
        }
    }
    let input = match written {
        Some(written) => {
            match written.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(result) => result,
                Err(_) => return Ok(None),
            }
        }
        None => Ok(()),
    };
    let [stdout, stderr] = captured;
    Ok(Some(Finished {
        output: Output {
            status,
            stdout,
            stderr,
        },
        input,
    }))
}

/// Runs `work` on its own thread; the receiver gets its result.
fn in_background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> mpsc::Receiver<T> {
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || {
        // The receiver is gone once the deadline passed; the send failing is
        // exactly that case and needs no handling.
        let _ = done.send(work());
    });
    result
}

fn read_all(mut pipe: impl Read) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The last line of stderr that says something. CLIs print banners, session ids
/// and warnings before the actual failure — "codex failed (exit 1)" tells nobody
/// they are over quota, and the quota line is the last one.
fn last_meaningful_line(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty() && !line.starts_with("---"))
        .map_or_else(
            || "no output".to_string(),
            |line| line.chars().take(300).collect(),
        )
}

// ─── Answer parsing ─────────────────────────────────────────────────────────

/// Pulls drafts out of whatever the model actually sent.
///
/// Models wrap JSON in code fences, preface it with "Here are three drafts:",
/// and occasionally answer in prose despite the instruction. All three are
/// handled: the JSON array is located and parsed, and a plain-prose answer
/// degrades to a single draft rather than to an error — a usable draft the user
/// can edit beats a failure over formatting.
///
/// Every `[` is a candidate, not just the first: a preamble can hold brackets
/// of its own ("[as requested]" is not JSON, a "[1]" citation is JSON but not
/// drafts). The first array of objects that yields a draft with text wins;
/// objects without a string `body` are skipped. The error completes the
/// sentence "… answered, but —".
pub fn parse_suggestions(answer: &str) -> std::result::Result<Vec<Suggestion>, &'static str> {
    // A draft-shaped array is the answer, whatever survives filtering. Falling
    // through to the prose path would hand back the raw JSON as a "draft" when
    // the model returned an array of blanks.
    let mut drafts_without_text = false;
    for (start, _) in answer.match_indices('[') {
        let Some(json) = extract_array(answer, start) else {
            continue;
        };
        let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
            continue;
        };
        if !items.is_empty() && !items.iter().any(serde_json::Value::is_object) {
            continue;
        }
        let drafts: Vec<Suggestion> = items.iter().filter_map(draft_from).collect();
        if !drafts.is_empty() {
            return Ok(drafts);
        }
        drafts_without_text = true;
    }
    if drafts_without_text {
        return Err("none of its drafts had a `body` with text in it");
    }

    let prose = strip_fences(answer);
    if prose.is_empty() {
        return Err("not with anything Windbag could read as a draft");
    }
    Ok(vec![Suggestion {
        body: prose,
        title: None,
        rationale: None,
    }])
}

/// One draft from one array element: an object whose `body` is a string with
/// text in it. Optional fields that are not strings are dropped, not fatal.
fn draft_from(item: &serde_json::Value) -> Option<Suggestion> {
    let text = |key: &str| item.get(key).and_then(serde_json::Value::as_str);
    let body = text("body").filter(|body| !body.trim().is_empty())?;
    Some(Suggestion {
        body: body.to_string(),
        title: text("title").map(str::to_string),
        rationale: text("rationale").map(str::to_string),
    })
}

/// Removes a leading fenced-code marker and its closing partner.
fn strip_fences(text: &str) -> String {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed.to_string();
    };
    // The opening fence may carry a language tag on the same line.
    let body = rest.split_once('\n').map_or("", |(_, after)| after);
    body.rsplit_once("```")
        .map_or(body, |(before, _)| before)
        .trim()
        .to_string()
}

/// The `[...]` opening at byte `start`, bracket-counted so an array containing
/// strings with brackets in them survives. Returns `None` when it never closes.
fn extract_array(text: &str, start: usize) -> Option<&str> {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;

    for (index, byte) in text.as_bytes().iter().enumerate().skip(start) {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'[' if !in_string => depth += 1,
            b']' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return text.get(start..=index);
                }
            }
            _ => {}
        }
    }
    None
}
