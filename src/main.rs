use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use anyhow::{Context, Result};
use base64::{engine::general_purpose, Engine as _};
use futures::StreamExt;
use keyring::Entry;
use log::{error, info, warn};
use rand::RngCore;
use teloxide::{
    net::Download,
    prelude::*,
    types::{InputFile, KeyboardButton, KeyboardMarkup, ParseMode, ReplyMarkup, UpdateKind},
    utils::command::BotCommands,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::Command as TokioCommand,
    sync::{Mutex, Semaphore},
    task::JoinSet,
    time::timeout,
};

/// Environment variable naming the single authorized Telegram user. Required — there is no
/// compiled-in default, so no build of this bot is bound to a particular person's account.
const TARGET_USER_ID_VAR: &str = "CODEC_TARGET_USER_ID";
/// Optional override for where uploaded files are written.
const UPLOAD_DIR_VAR: &str = "CODEC_UPLOAD_DIR";
/// Optional overrides for the TCP bridge bind address.
const TCP_ADDR_VAR: &str = "CODEC_TCP_ADDR";
const TCP_PORT_VAR: &str = "CODEC_TCP_PORT";
const DEFAULT_TCP_PORT: u16 = 8888;
/// TCP bridge limits. `/help` is formatted from these, so it cannot drift from them.
const TCP_MAX_CLIENTS: usize = 32;
const TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const TCP_SEND_TIMEOUT: Duration = Duration::from_secs(30);
const TCP_ACCEPT_BACKOFF: Duration = Duration::from_millis(250);
/// Optional override for the Claude Code executable `/agent` runs.
const CLAUDE_BIN_VAR: &str = "CODEC_CLAUDE_BIN";
/// Optional shell file sourced before every `/cmd`, `/shell`, and keyboard command.
const SHELL_INIT_VAR: &str = "CODEC_SHELL_INIT";
const MESSAGE_BUFFER_SIZE: usize = 1024;
const DEFAULT_SHELL_TIMEOUT: u64 = 180;
const MAX_FILE_SIZE_DOWNLOAD: u64 = 50 * 1024 * 1024; // 50MB (sendDocument bot limit)
const MAX_FILE_SIZE_UPLOAD: u64 = 20 * 1024 * 1024; // 20MB (getFile bot limit)
// Headroom under Telegram's 4096-byte message limit after code-fence escaping + fences.
const OUTPUT_CHUNK_CHARS: usize = 3500;

/// Stand-in id for an update with no identifiable sender (channel posts, poll updates,
/// deserialization errors). It is never a real Telegram user id, and `resolve_target_user_id`
/// refuses to authorize it, so senderless updates always fail the access check.
const NO_SENDER: UserId = UserId(0);

/// How many distinct strangers we remember having flagged. Past this, the oldest is evicted —
/// bounding memory against a flood of throwaway accounts.
const MAX_TRACKED_UNAUTHORIZED: usize = 1024;
/// Rolling window for the notification rate limit.
const FLAG_WINDOW: Duration = Duration::from_secs(3600);
/// Most owner notifications emitted per `FLAG_WINDOW`, regardless of how many distinct
/// strangers show up. Everything over the limit is still logged.
const MAX_FLAGS_PER_WINDOW: u32 = 10;
/// Cap on quoted message content in logs and flags.
const FLAG_PREVIEW_CHARS: usize = 200;

/// Argument `/selfdestruction` requires before it will delete the binary and reboot. A single
/// mistyped message should not be able to take the machine down.
const SELFDESTRUCT_CONFIRMATION: &str = "CONFIRM";

/// Build identity: `<git commit hash>_<build date>_<build time>`, stamped by `build.rs` at
/// compile time. The hash is abbreviated, carries a `-dirty` suffix when built from a modified
/// working tree, and is `nogit` when built outside a git repository. The timestamp is UTC.
const VERSION: &str = concat!(
    env!("CODEC_GIT_HASH"),
    "_",
    env!("CODEC_BUILD_DATE"),
    "_",
    env!("CODEC_BUILD_TIME")
);

/// The single authorized user, resolved once by [`init_target_user_id`] during startup.
static TARGET_USER_ID: OnceLock<UserId> = OnceLock::new();

/// Parse the configured target user id.
///
/// There is deliberately no fallback: a missing or invalid value is a hard error that stops
/// the bot at startup. An access-control default is the kind of setting that gets forgotten,
/// and the failure mode — a running bot that answers to someone else's account — is silent.
/// Better to refuse to start and say so.
///
/// Returns a ready-to-print error message on failure. Split out from [`init_target_user_id`]
/// so the validation is testable without touching the process environment or the `OnceLock`.
fn parse_target_user_id(raw: Option<&str>) -> Result<UserId, String> {
    let Some(raw) = raw else {
        return Err(format!(
            "{var} is not set.\n\n\
             This bot serves exactly one Telegram user and has no built-in default, so the id \
             must be supplied explicitly:\n\n    export {var}=<your numeric telegram user id>\n\n\
             To find your id: start the bot with any placeholder id, send it a message, and read \
             the `user_id=` field from the DENIED line it logs (run with RUST_LOG=info).",
            var = TARGET_USER_ID_VAR
        ));
    };

    match raw.trim().parse::<u64>() {
        // Zero is `NO_SENDER`, the sentinel for "this update has no sender". Honoring it would
        // authorize every senderless update — channel posts above all — and invert the entire
        // access model.
        Ok(0) => Err(format!(
            "{}=0 is not a valid user id: zero is the internal sentinel for an update with no \
             sender, so accepting it would authorize every senderless update.",
            TARGET_USER_ID_VAR
        )),
        Ok(id) => Ok(UserId(id)),
        Err(e) => Err(format!(
            "{}={:?} is not a valid Telegram user id ({}). It must be a positive integer.",
            TARGET_USER_ID_VAR, raw, e
        )),
    }
}

/// Resolve the authorized user id from the environment and cache it. Must be called once,
/// early in `main`, before any handler can run.
fn init_target_user_id() -> Result<UserId> {
    let raw = match env::var(TARGET_USER_ID_VAR) {
        Ok(raw) => Some(raw),
        Err(env::VarError::NotPresent) => None,
        Err(e) => {
            anyhow::bail!("{} is set but unreadable: {}", TARGET_USER_ID_VAR, e);
        }
    };

    let user_id = parse_target_user_id(raw.as_deref()).map_err(|e| anyhow::anyhow!("{}", e))?;
    let _ = TARGET_USER_ID.set(user_id);
    Ok(user_id)
}

/// The authorized user id.
///
/// Panics only if called before [`init_target_user_id`], which would be a wiring bug rather
/// than a runtime condition — `main` initializes it before the dispatcher starts.
fn target_user_id() -> UserId {
    *TARGET_USER_ID
        .get()
        .expect("target user id must be initialized in main before any handler runs")
}

/// Address the TCP bridge binds to, resolved once by [`init_tcp_bind`] during startup.
static TCP_BIND_ADDR: OnceLock<SocketAddr> = OnceLock::new();

/// Parse the TCP bridge bind address from its two environment variables.
///
/// Address and port are parsed separately and combined with [`SocketAddr::new`], rather than
/// parsed from one `host:port` string — that way IPv6 needs no bracket handling (`::1` is
/// written plainly) and each variable gets its own error message.
///
/// Defaults to `127.0.0.1:8888`. Returns a ready-to-print error message on failure; split out
/// from [`init_tcp_bind`] so it is testable without the process environment.
fn parse_tcp_bind(addr_raw: Option<&str>, port_raw: Option<&str>) -> Result<SocketAddr, String> {
    let ip: IpAddr = match addr_raw {
        Some(raw) => raw.trim().parse().map_err(|e| {
            format!(
                "{}={:?} is not a valid IP address ({}). Give a bare address such as 127.0.0.1, \
                 0.0.0.0, ::1, or :: — no port, no brackets, no hostname.",
                TCP_ADDR_VAR, raw, e
            )
        })?,
        None => IpAddr::V4(Ipv4Addr::LOCALHOST),
    };

    let port: u16 = match port_raw {
        Some(raw) => raw.trim().parse().map_err(|e| {
            format!(
                "{}={:?} is not a valid port ({}). Give a number in 0-65535, where 0 asks the OS \
                 to pick a free port.",
                TCP_PORT_VAR, raw, e
            )
        })?,
        None => DEFAULT_TCP_PORT,
    };

    Ok(SocketAddr::new(ip, port))
}

/// Resolve the TCP bridge bind address and cache it. Must be called once, early in `main`.
fn init_tcp_bind() -> Result<SocketAddr> {
    let addr_raw = env::var(TCP_ADDR_VAR).ok();
    let port_raw = env::var(TCP_PORT_VAR).ok();

    let addr = parse_tcp_bind(addr_raw.as_deref(), port_raw.as_deref())
        .map_err(|e| anyhow::anyhow!("{}", e))?;

    // Binding off-loopback is allowed — a container bridge or VPN interface is a legitimate
    // target — but the listener has no authentication whatsoever, so the blast radius changes
    // from "any local process" to "anyone who can route to this address". Say so loudly rather
    // than letting a one-word config change quietly widen it.
    if !addr.ip().is_loopback() {
        warn!(
            "TCP bridge is bound to {}, which is NOT loopback. This listener is UNAUTHENTICATED: \
             anyone able to reach that address can post arbitrary messages into your Telegram \
             chat as this bot. Firewall it, or set {}=127.0.0.1.",
            addr, TCP_ADDR_VAR
        );
    }

    let _ = TCP_BIND_ADDR.set(addr);
    Ok(addr)
}

/// The TCP bridge bind address.
///
/// Panics only if called before [`init_tcp_bind`], which would be a wiring bug rather than a
/// runtime condition — `main` initializes it before anything binds.
fn tcp_bind() -> SocketAddr {
    *TCP_BIND_ADDR
        .get()
        .expect("tcp bind address must be initialized in main before the bridge starts")
}

/// Claude Code executable for `/agent`, or the reason `/agent` is disabled. Resolved once by
/// [`init_claude_bin`] during startup.
static CLAUDE_BIN: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// Validate the Claude Code executable, from an explicit override or the default install
/// location under `home`. Split out from [`init_claude_bin`] so it is testable without the
/// process environment.
///
/// Returns the path as given, not its canonical target. The native installer makes
/// `~/.local/bin/claude` a symlink into a versioned directory and deletes old versions when it
/// auto-updates; keeping the canonical target would break `/agent` until a restart.
fn resolve_claude_bin(override_path: Option<&Path>, home: Option<&Path>) -> Result<PathBuf> {
    let path = match override_path {
        Some(path) => path.to_path_buf(),
        None => home
            .context("Cannot find home directory for CODEC_CLAUDE_BIN")?
            .join(".local/bin/claude"),
    };
    anyhow::ensure!(
        path.is_absolute(),
        "CODEC_CLAUDE_BIN must be an absolute path"
    );
    let resolved = path
        .canonicalize()
        .with_context(|| format!("Cannot resolve {}", path.display()))?;
    anyhow::ensure!(
        resolved.metadata()?.is_file(),
        "CODEC_CLAUDE_BIN must point to a regular executable file"
    );
    // Ask the kernel rather than testing mode bits: `mode & 0o111` accepts a file only some
    // *other* user may execute (0o701, or 0o710 with a foreign group), which would pass here
    // and then fail every /agent with EACCES. AT_EACCESS checks the effective ids, which are
    // the ones exec uses.
    let c_path = std::ffi::CString::new(resolved.as_os_str().as_bytes())
        .context("CODEC_CLAUDE_BIN contains a NUL byte")?;
    // SAFETY: `c_path` is a valid NUL-terminated string that outlives the call.
    let rc = unsafe { libc::faccessat(libc::AT_FDCWD, c_path.as_ptr(), libc::X_OK, libc::AT_EACCESS) };
    if rc != 0 {
        anyhow::bail!(
            "CODEC_CLAUDE_BIN {} is not executable by this user: {}",
            resolved.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(path)
}

/// Resolve the Claude Code executable and cache the outcome. Must be called once, early in
/// `main`.
///
/// Unlike the other startup config, a bad value does not abort startup: it disables `/agent`
/// only, with a warning here and an explanation when `/agent` is used. Losing `/shell` and the
/// rest of the bot over an optional feature would be the worse trade.
fn init_claude_bin() {
    let configured = env::var_os(CLAUDE_BIN_VAR).map(PathBuf::from);
    let home = dirs::home_dir();
    let resolved = resolve_claude_bin(configured.as_deref(), home.as_deref())
        .map_err(|e| format!("{:#}", e));
    match &resolved {
        Ok(path) => info!("Claude Code executable: {}", path.display()),
        Err(reason) => warn!("/agent disabled: {}. Set {} and restart.", reason, CLAUDE_BIN_VAR),
    }
    let _ = CLAUDE_BIN.set(resolved);
}

/// The Claude Code executable, or why `/agent` is unavailable.
///
/// Panics only if called before [`init_claude_bin`], which would be a wiring bug rather than a
/// runtime condition — `main` initializes it before the dispatcher starts.
fn claude_bin() -> Result<&'static Path, &'static str> {
    match CLAUDE_BIN
        .get()
        .expect("claude executable must be initialized in main before any handler runs")
    {
        Ok(path) => Ok(path),
        Err(reason) => Err(reason),
    }
}

/// Shell file sourced before each command, resolved once by [`init_shell_init`].
static SHELL_INIT: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Validate the `CODEC_SHELL_INIT` value. Unset or blank means no init file.
///
/// Only existence is checked here; the file's contents are read by the shell on every command,
/// so edits take effect without a restart.
fn parse_shell_init(raw: Option<&str>) -> Result<Option<PathBuf>, String> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(format!(
            "{}={:?} must be an absolute path (no ~ or variable expansion).",
            SHELL_INIT_VAR, raw
        ));
    }
    if !path.is_file() {
        return Err(format!("{}={:?} is not a readable file.", SHELL_INIT_VAR, raw));
    }
    Ok(Some(path))
}

/// Resolve the shell init file and cache it. Must be called once, early in `main`.
fn init_shell_init() -> Result<Option<PathBuf>> {
    let raw = env::var(SHELL_INIT_VAR).ok();
    let init = parse_shell_init(raw.as_deref()).map_err(|e| anyhow::anyhow!("{}", e))?;
    let _ = SHELL_INIT.set(init.clone());
    Ok(init)
}

/// The shell init file, if one is configured.
///
/// Panics only if called before [`init_shell_init`], which would be a wiring bug rather than a
/// runtime condition — `main` initializes it before the dispatcher starts.
fn shell_init() -> Option<&'static Path> {
    SHELL_INIT
        .get()
        .expect("shell init must be initialized in main before any handler runs")
        .as_deref()
}

/// Directory uploaded files are written to.
///
/// Defaults to the platform's local data directory (`~/.local/share/codec/uploads` on Linux,
/// `~/Library/Application Support/codec/uploads` on macOS), overridable with
/// `CODEC_UPLOAD_DIR`. Falls back to a subdirectory of the system temp dir only if the data
/// directory cannot be determined.
fn upload_dir() -> PathBuf {
    if let Some(dir) = env::var_os(UPLOAD_DIR_VAR) {
        return PathBuf::from(dir);
    }

    dirs::data_local_dir()
        .unwrap_or_else(env::temp_dir)
        .join("codec")
        .join("uploads")
}

// Escape special characters for MarkdownV2 (regular text, outside code entities).
fn escape_markdownv2(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '_' | '*' | '[' | ']' | '(' | ')' | '~' | '`' | '>' | '#' | '+' | '-' | '=' | '|'
            | '{' | '}' | '.' | '!' | '\\' => format!("\\{}", c),
            _ => c.to_string(),
        })
        .collect()
}

// Escape content that lives inside a `pre`/`code` entity: only backslash and backtick matter.
fn escape_markdownv2_code(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\\' | '`' => format!("\\{}", c),
            _ => c.to_string(),
        })
        .collect()
}

/// Send a message, retrying as plain text if MarkdownV2 parsing fails, instead of panicking.
async fn send_message_safe(
    bot: &Bot,
    chat_id: ChatId,
    text: String,
    parse_mode: Option<ParseMode>,
) -> ResponseResult<teloxide::types::Message> {
    let mut request = bot.send_message(chat_id, &text);
    if let Some(mode) = parse_mode {
        request = request.parse_mode(mode);
    }

    match request.await {
        Ok(msg) => Ok(msg),
        Err(teloxide::RequestError::Api(api_error)) => {
            let error_message = format!("{:?}", api_error);
            if error_message.contains("can't parse entities")
                || error_message.contains("reserved and must be escaped")
            {
                warn!("MarkdownV2 parse error, retrying as plain text: {}", error_message);
                bot.send_message(chat_id, &text).await
            } else {
                Err(teloxide::RequestError::Api(api_error))
            }
        }
        Err(e) => Err(e),
    }
}

/// Send program output as one or more MarkdownV2 code blocks.
///
/// The *raw* body is chunked first (so we never split a code fence), then each chunk is
/// escaped for code content and wrapped in a fence. `header_md` (already MarkdownV2-safe) is
/// prepended to the first chunk only. On a parse-entity error, the chunk is resent as plain text.
async fn send_output(
    bot: &Bot,
    chat_id: ChatId,
    header_md: Option<&str>,
    body_raw: &str,
) -> ResponseResult<()> {
    let chars: Vec<char> = body_raw.chars().collect();
    let chunks: Vec<&[char]> = if chars.is_empty() {
        vec![&[][..]]
    } else {
        chars.chunks(OUTPUT_CHUNK_CHARS).collect()
    };

    for (i, chunk) in chunks.iter().enumerate() {
        let raw_chunk: String = chunk.iter().collect();
        let body = if raw_chunk.is_empty() {
            "(no output)".to_string()
        } else {
            escape_markdownv2_code(&raw_chunk)
        };

        let mut text = String::new();
        if i == 0 {
            if let Some(h) = header_md {
                text.push_str(h);
                text.push('\n');
            }
        }
        text.push_str("```\n");
        text.push_str(&body);
        text.push_str("\n```");

        match bot
            .send_message(chat_id, &text)
            .parse_mode(ParseMode::MarkdownV2)
            .await
        {
            Ok(_) => {}
            Err(teloxide::RequestError::Api(api_error)) => {
                let error_message = format!("{:?}", api_error);
                if error_message.contains("can't parse entities")
                    || error_message.contains("reserved and must be escaped")
                {
                    warn!("MarkdownV2 parse error in send_output, sending plain: {}", error_message);
                    let plain = if i == 0 {
                        match header_md {
                            Some(h) => format!("{}\n{}", h, raw_chunk),
                            None => raw_chunk.clone(),
                        }
                    } else {
                        raw_chunk.clone()
                    };
                    bot.send_message(chat_id, plain).await?;
                } else {
                    return Err(teloxide::RequestError::Api(api_error));
                }
            }
            Err(e) => return Err(e),
        }

        tokio::time::sleep(Duration::from_millis(100)).await; // Rate limiting
    }

    Ok(())
}

/// What to do about an unauthorized update, as decided by [`FlagTracker::record`].
#[derive(Debug, PartialEq, Eq)]
enum FlagDecision {
    /// Notify the owner. `suppressed` is the number of flags the rate limit dropped since the
    /// last notification, so the message can admit that it is not the whole picture.
    Notify { suppressed: u32 },
    /// Write the audit log line but send nothing — either this stranger has already been
    /// flagged, or the rate limit is saturated.
    LogOnly,
}

/// Decides which unauthorized contacts are worth waking the owner for.
///
/// Two limits, both needed. Once-per-user keeps a persistent stranger from becoming a
/// notification treadmill. The per-window ceiling keeps someone with a pool of throwaway
/// accounts from doing the same thing at scale — without it, once-per-user is no limit at all.
/// The set of remembered ids is bounded and evicts oldest-first, so memory can't grow without
/// end either; an evicted stranger who returns is simply flagged again, which is the safe
/// direction to err.
///
/// Deliberately not persisted across restarts: probing that resumes after a restart is
/// something the owner should hear about again.
struct FlagTracker {
    seen: HashSet<UserId>,
    order: VecDeque<UserId>,
    window_started: Instant,
    window_count: u32,
    suppressed: u32,
}

impl FlagTracker {
    fn new(now: Instant) -> Self {
        Self {
            seen: HashSet::new(),
            order: VecDeque::new(),
            window_started: now,
            window_count: 0,
            suppressed: 0,
        }
    }

    fn record(&mut self, user_id: UserId, now: Instant) -> FlagDecision {
        if !self.seen.insert(user_id) {
            return FlagDecision::LogOnly;
        }
        self.order.push_back(user_id);
        while self.order.len() > MAX_TRACKED_UNAUTHORIZED {
            if let Some(evicted) = self.order.pop_front() {
                self.seen.remove(&evicted);
            }
        }

        if now.duration_since(self.window_started) >= FLAG_WINDOW {
            self.window_started = now;
            self.window_count = 0;
        }

        if self.window_count < MAX_FLAGS_PER_WINDOW {
            self.window_count += 1;
            FlagDecision::Notify {
                suppressed: std::mem::take(&mut self.suppressed),
            }
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
            FlagDecision::LogOnly
        }
    }
}

#[derive(Clone)]
pub struct BotState {
    pub current_working_directory: Arc<Mutex<PathBuf>>,
    pub shell_timeout: Arc<Mutex<u64>>,
    pub claude_api_key: Arc<Mutex<Option<String>>>,
    pub commands_map: HashMap<String, String>,
    pub tcp_started: Arc<AtomicBool>,
    flags: Arc<Mutex<FlagTracker>>,
}

impl Default for BotState {
    fn default() -> Self {
        let mut commands_map = HashMap::new();
        commands_map.insert("Who logged".to_string(), "who".to_string());
        commands_map.insert("IP Address".to_string(), ip_address_command().to_string());

        Self {
            current_working_directory: Arc::new(Mutex::new(env::current_dir().unwrap())),
            shell_timeout: Arc::new(Mutex::new(DEFAULT_SHELL_TIMEOUT)),
            claude_api_key: Arc::new(Mutex::new(None)),
            commands_map,
            tcp_started: Arc::new(AtomicBool::new(false)),
            flags: Arc::new(Mutex::new(FlagTracker::new(Instant::now()))),
        }
    }
}

#[derive(BotCommands, Clone)]
#[command(rename_rule = "lowercase", description = "These commands are supported:")]
enum Command {
    #[command(description = "Display this help message")]
    Help,
    #[command(description = "Show build version (commit hash and build timestamp)")]
    Version,
    #[command(description = "Show user information")]
    Info,
    #[command(description = "Echo the provided text")]
    Echo { text: String },
    #[command(description = "Execute shell command synchronously")]
    Cmd { command: String },
    #[command(description = "Execute shell command asynchronously")]
    Shell { command: String },
    #[command(description = "Change current working directory")]
    Cd { path: String },
    #[command(description = "Set/get shell command timeout")]
    Cmdtimeout { seconds: String },
    #[command(description = "Send request to Claude AI")]
    Agent { request: String },
    #[command(description = "Set Claude API key, optional if Claude Code is logged in (message is deleted immediately)")]
    Agentkey { api_key: String },
    #[command(description = "Download file from filesystem")]
    Download { file_path: String },
    #[command(description = "Start TCP server")]
    Start,
    #[command(description = "Delete this binary and reboot; requires: /selfdestruction CONFIRM")]
    Selfdestruction { confirm: String },
    #[command(description = "Exit the bot")]
    Exit,
}

fn check_user(user_id: UserId) -> bool {
    user_id == target_user_id()
}

/// The sender of an update, or [`NO_SENDER`] when it has none.
fn update_sender(upd: &Update) -> UserId {
    upd.user().map(|u| u.id).unwrap_or(NO_SENDER)
}

/// Quote untrusted text for a log line or a flag: control characters flattened to spaces so a
/// hostile payload can't forge log lines, length capped, and the result `Debug`-quoted.
fn preview(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(FLAG_PREVIEW_CHARS)
        .collect();

    if text.chars().count() > FLAG_PREVIEW_CHARS {
        format!("{:?}…", flat)
    } else {
        format!("{:?}", flat)
    }
}

/// One-line description of a message's payload — text if there is any, otherwise the media
/// kind plus its caption.
fn describe_message(msg: &Message) -> String {
    if let Some(text) = msg.text() {
        return format!("text {}", preview(text));
    }

    let kind = if msg.photo().is_some() {
        "photo"
    } else if msg.voice().is_some() {
        "voice note"
    } else if msg.video_note().is_some() {
        "video note"
    } else if msg.video().is_some() {
        "video"
    } else if msg.audio().is_some() {
        "audio"
    } else if msg.animation().is_some() {
        "animation"
    } else if msg.sticker().is_some() {
        "sticker"
    } else if msg.document().is_some() {
        "document"
    } else if msg.location().is_some() {
        "location"
    } else if msg.venue().is_some() {
        "venue"
    } else if msg.contact().is_some() {
        "contact"
    } else if msg.poll().is_some() {
        "poll"
    } else if msg.dice().is_some() {
        "dice"
    } else if msg.new_chat_members().is_some() {
        "chat members added"
    } else if msg.left_chat_member().is_some() {
        "chat member left"
    } else {
        "no text or recognized media"
    };

    match msg.caption() {
        Some(caption) => format!("{} with caption {}", kind, preview(caption)),
        None => kind.to_string(),
    }
}

/// One-line description of any update kind, so the audit log records what a stranger actually
/// sent rather than merely that they made contact.
fn describe_update(upd: &Update) -> String {
    match &upd.kind {
        UpdateKind::Message(m) => format!("message: {}", describe_message(m)),
        UpdateKind::EditedMessage(m) => format!("edited message: {}", describe_message(m)),
        UpdateKind::ChannelPost(m) => format!("channel post: {}", describe_message(m)),
        UpdateKind::EditedChannelPost(m) => {
            format!("edited channel post: {}", describe_message(m))
        }
        UpdateKind::InlineQuery(q) => format!("inline query: {}", preview(&q.query)),
        UpdateKind::ChosenInlineResult(r) => {
            format!("chosen inline result: {}", preview(&r.result_id))
        }
        UpdateKind::CallbackQuery(q) => match &q.data {
            Some(data) => format!("callback query: {}", preview(data)),
            None => "callback query (no data)".to_string(),
        },
        UpdateKind::ShippingQuery(_) => "shipping query".to_string(),
        UpdateKind::PreCheckoutQuery(_) => "pre-checkout query".to_string(),
        UpdateKind::Poll(_) => "poll state update".to_string(),
        UpdateKind::PollAnswer(_) => "poll answer".to_string(),
        UpdateKind::MyChatMember(m) => format!(
            "my_chat_member: {} -> {}",
            preview(&format!("{:?}", m.old_chat_member.kind)),
            preview(&format!("{:?}", m.new_chat_member.kind))
        ),
        UpdateKind::ChatMember(m) => format!(
            "chat_member: {} -> {}",
            preview(&format!("{:?}", m.old_chat_member.kind)),
            preview(&format!("{:?}", m.new_chat_member.kind))
        ),
        UpdateKind::ChatJoinRequest(_) => "chat join request".to_string(),
        UpdateKind::Error(_) => "unparsable update".to_string(),
    }
}

/// Terminal handler for every update that did not come from the authorized user.
///
/// It never replies to the sender — the stranger gets total silence, and cannot even tell
/// whether the bot is running. All it does is write an audit line and, subject to
/// [`FlagTracker`]'s once-per-user rule and rate limit, forward a flag to the owner.
///
/// Registered as the first branch of the handler tree, so it applies to every update kind
/// rather than only the ones with a dedicated handler.
async fn handle_unauthorized(bot: Bot, upd: Update, state: BotState) -> ResponseResult<()> {
    let user = upd.user();
    let user_id = user.map(|u| u.id).unwrap_or(NO_SENDER);
    let username = user
        .and_then(|u| u.username.as_deref())
        .unwrap_or("(none)")
        .to_string();
    let name = user.map(|u| u.full_name()).unwrap_or_else(|| "(none)".to_string());
    let chat = upd
        .chat()
        .map(|c| c.id.to_string())
        .unwrap_or_else(|| "(none)".to_string());
    let what = describe_update(&upd);

    warn!(
        "DENIED update_id={} user_id={} username=@{} name={} chat={} | {}",
        upd.id,
        user_id,
        username,
        preview(&name),
        chat,
        what
    );

    let suppressed = {
        let mut tracker = state.flags.lock().await;
        match tracker.record(user_id, Instant::now()) {
            FlagDecision::Notify { suppressed } => suppressed,
            FlagDecision::LogOnly => return Ok(()),
        }
    };

    // Plain text, no parse mode: the payload is attacker-controlled and there is no reason to
    // hand it a markup parser.
    let mut flag = format!(
        "⚠️ Unauthorized contact\n\nuser id: {}\nusername: @{}\nname: {}\nchat: {}\nsent: {}",
        user_id, username, name, chat, what
    );
    if suppressed > 0 {
        flag.push_str(&format!(
            "\n\n({} further attempt(s) were logged but not sent, per the rate limit)",
            suppressed
        ));
    }

    if let Err(e) = bot.send_message(target_user_id(), flag).await {
        error!("Failed to send unauthorized-access flag: {}", e);
    }

    Ok(())
}

/// Fail-closed second layer for the owner-only message handlers.
///
/// The dispatcher's gate branch should already have consumed anything from a stranger, so a
/// `false` here means the handler tree was rewired incorrectly. Drop the update and log loudly
/// rather than trusting the tree's shape.
fn owner_only(msg: &Message, handler: &str) -> bool {
    let user_id = msg.from().map(|user| user.id).unwrap_or(NO_SENDER);
    if check_user(user_id) {
        return true;
    }
    error!(
        "BUG: unauthorized user {} reached {} — the access gate branch did not consume this \
         update; dropping it",
        user_id, handler
    );
    false
}

// File-based storage functions as fallback for when keyring is unavailable
fn get_api_key_file_path() -> Result<PathBuf> {
    let config_dir = dirs::config_dir()
        .context("Failed to get config directory")?
        .join("codec");
    std::fs::create_dir_all(&config_dir)?;
    // Owner-only directory; this is the real confidentiality boundary for the stored key.
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(config_dir.join("claude_api_key.enc"))
}

/// Derive an obfuscation key from the hostname.
///
/// NOTE: this is NOT cryptographic. The hostname is not secret, so anyone who can read the
/// encrypted file can also reconstruct this key. It only obfuscates the key at rest.
/// Confidentiality relies entirely on the 0600 file / 0700 directory permissions.
fn derive_obfuscation_key_from_hostname() -> Result<[u8; 32]> {
    let hostname = hostname::get()
        .context("Failed to get hostname")?
        .to_string_lossy()
        .to_string();

    let mut key = [0u8; 32];
    let hostname_bytes = hostname.as_bytes();
    for (i, byte) in hostname_bytes.iter().cycle().take(32).enumerate() {
        key[i] = byte.wrapping_add(i as u8);
    }
    Ok(key)
}

fn encrypt_api_key(api_key: &str) -> Result<String> {
    let key = derive_obfuscation_key_from_hostname()?;
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| anyhow::anyhow!("Invalid key length: {}", e))?;

    let mut nonce_bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);

    let ciphertext = cipher
        .encrypt(nonce, api_key.as_bytes())
        .map_err(|e| anyhow::anyhow!("Encryption failed: {}", e))?;

    let mut result = nonce_bytes.to_vec();
    result.extend_from_slice(&ciphertext);

    Ok(general_purpose::STANDARD.encode(result))
}

fn decrypt_api_key(encrypted_data: &str) -> Result<String> {
    let key = derive_obfuscation_key_from_hostname()?;
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| anyhow::anyhow!("Invalid key length: {}", e))?;

    let data = general_purpose::STANDARD.decode(encrypted_data)?;
    if data.len() < 12 {
        return Err(anyhow::anyhow!("Invalid encrypted data"));
    }

    let (nonce_bytes, ciphertext) = data.split_at(12);
    let nonce = Nonce::from_slice(nonce_bytes);

    let plaintext = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|e| anyhow::anyhow!("Decryption failed: {}", e))?;

    String::from_utf8(plaintext).context("Invalid UTF-8 in decrypted data")
}

async fn save_api_key_to_file(api_key: &str) -> Result<()> {
    let file_path = get_api_key_file_path()?;
    let encrypted = encrypt_api_key(api_key)?;
    tokio::fs::write(&file_path, encrypted).await?;
    // Owner read/write only.
    tokio::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600)).await?;
    Ok(())
}

async fn load_api_key_from_file() -> Option<String> {
    let file_path = get_api_key_file_path().ok()?;
    if !file_path.exists() {
        return None;
    }

    let encrypted_data = tokio::fs::read_to_string(file_path).await.ok()?;
    decrypt_api_key(&encrypted_data).ok()
}

async fn load_claude_api_key() -> Option<String> {
    let hostname = hostname::get().ok()?.to_string_lossy().to_string();

    // First try to load from keyring
    if let Ok(entry) = Entry::new("claude", &hostname) {
        if let Ok(password) = entry.get_password() {
            info!("Claude API key loaded from keyring");
            return Some(password);
        }
    }

    // Fallback to file-based storage
    if let Some(api_key) = load_api_key_from_file().await {
        info!("Claude API key loaded from file storage");
        return Some(api_key);
    }

    None
}

async fn save_claude_api_key(api_key: &str) -> Result<()> {
    let hostname = hostname::get()
        .context("Failed to get hostname")?
        .to_string_lossy()
        .to_string();

    // First try to save to keyring
    if let Ok(entry) = Entry::new("claude", &hostname) {
        match entry.set_password(api_key) {
            Ok(()) => {
                info!("Claude API key saved to keyring");
                return Ok(());
            }
            Err(e) => {
                warn!("Failed to save API key to keyring: {}. Falling back to file storage.", e);
            }
        }
    }

    // Fallback to file-based storage
    save_api_key_to_file(api_key)
        .await
        .context("Failed to save API key to file storage")?;
    info!("Claude API key saved to file storage");
    Ok(())
}

/// The interface-listing command appropriate for the host OS.
/// macOS ships `ifconfig`, Windows ships `ipconfig`, and Linux/Ubuntu ship iproute2 (`ip`).
fn ip_address_command() -> &'static str {
    match std::env::consts::OS {
        "macos" => "ifconfig",
        "windows" => "ipconfig",
        _ => "ip addr", // linux/ubuntu and other unixes
    }
}

/// The shell and its "run this string" flag for the OS this binary was built for.
fn command_shell() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("zsh", "-lc")
    }
}

/// Build the shell invocation for a `/cmd`-style command, sourcing `init` first if given.
///
/// The init path reaches the shell as an environment variable, never spliced into the script,
/// so no character in it can be read as shell syntax. The login shell's own profile still runs
/// first, so the init file can extend the PATH it sets up.
///
/// A missing or unreadable init file fails the command with exit 126 rather than running it in
/// an environment the user did not expect; the message lands in the reported STDERR.
///
/// The shell leads its own process group so a timeout can kill everything the command started,
/// not just the shell; see [`run_with_tree_kill`].
fn shell_command(command: &str, working_dir: &Path, init: Option<&Path>) -> TokioCommand {
    let (shell, shell_flag) = command_shell();
    let mut cmd = TokioCommand::new(shell);
    cmd.arg(shell_flag);
    match init {
        Some(init) if !cfg!(windows) => {
            cmd.arg(format!(
                "[ -r \"${var}\" ] || {{ echo \"codec: cannot read {var}=${var}\" >&2; exit 126; }}\n\
                 . \"${var}\"\n{command}",
                var = SHELL_INIT_VAR,
                command = command
            ))
            .env(SHELL_INIT_VAR, init);
        }
        _ => {
            cmd.arg(command);
        }
    }
    cmd.current_dir(working_dir)
        .process_group(0)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Kills a command and everything it started if dropped while armed.
///
/// `kill_on_drop` alone signals only the direct child: `sleep 60; touch x` would leave `sleep`
/// running and `x` created after the user was told the command timed out. Killing the process
/// group is not enough either: Claude Code starts each Bash tool call in a new session, outside
/// its group. So the guard walks the process tree from the root, which must still be alive for
/// its descendants to be found — once it dies they are reparented to init and lost. That is why
/// [`run_with_tree_kill`] drops this guard before the child handle.
///
/// Best effort: a process that daemonizes itself (double fork plus setsid) escapes both the
/// tree and the group.
struct ProcessTreeKill(Option<libc::pid_t>);

impl ProcessTreeKill {
    /// The command finished on its own; leave anything it backgrounded on purpose alone.
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessTreeKill {
    fn drop(&mut self) {
        if let Some(root) = self.0 {
            kill_process_tree(root);
        }
    }
}

/// Parse `ps -A -o pid= -o ppid=` output into (pid, ppid) pairs, skipping malformed lines.
fn parse_process_table(ps_output: &str) -> Vec<(libc::pid_t, libc::pid_t)> {
    ps_output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            Some((pid, ppid))
        })
        .collect()
}

/// All transitive descendants of `root` in a (pid, ppid) table, not including `root`.
fn descendants(table: &[(libc::pid_t, libc::pid_t)], root: libc::pid_t) -> Vec<libc::pid_t> {
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, ppid) in table {
            if ppid == parent && pid != root && !found.contains(&pid) {
                found.push(pid);
                frontier.push(pid);
            }
        }
    }
    found
}

/// SIGKILL `root`, its descendants, and its process group.
///
/// Everything found is SIGSTOPped first and the tree re-read, so a process forked between the
/// snapshot and the kill is still caught. `ps` is used rather than per-OS process APIs; this
/// runs only on the timeout path, so its cost does not matter.
fn kill_process_tree(root: libc::pid_t) {
    let mut seen = vec![root];
    for _ in 0..3 {
        let table = match std::process::Command::new("ps")
            .args(["-A", "-o", "pid=", "-o", "ppid="])
            .output()
        {
            Ok(out) => parse_process_table(&String::from_utf8_lossy(&out.stdout)),
            Err(e) => {
                error!("Cannot list processes to kill timed-out command tree: {}", e);
                break;
            }
        };
        let fresh: Vec<_> = descendants(&table, root)
            .into_iter()
            .filter(|pid| !seen.contains(pid))
            .collect();
        if fresh.is_empty() {
            break;
        }
        for &pid in &fresh {
            // SAFETY: plain syscall on a pid observed as a live descendant a moment ago.
            unsafe { libc::kill(pid, libc::SIGSTOP) };
        }
        seen.extend(fresh);
    }
    // SAFETY: plain syscalls. `root` is our unreaped child, so neither its pid nor its group id
    // can have been reused.
    unsafe {
        libc::kill(root, libc::SIGSTOP);
        for &pid in &seen {
            libc::kill(pid, libc::SIGKILL);
        }
        // Group members that were already orphaned (and so missing from the tree).
        libc::killpg(root, libc::SIGKILL);
    }
}

/// Run a command built by [`shell_command`] or [`claude_command`] (both make it a process group
/// leader), killing it and everything it started on timeout or cancellation. A `timeout_secs`
/// of 0 waits indefinitely.
async fn run_with_tree_kill(mut cmd: TokioCommand, timeout_secs: u64) -> Result<std::process::Output> {
    let child = cmd.spawn()?;
    let pid = child.id().map(|id| id as libc::pid_t);
    let wait = child.wait_with_output();
    tokio::pin!(wait);
    // Declared after `wait`, so on cancellation it drops first and walks the tree while the
    // root is still alive; `kill_on_drop` on the root then fires harmlessly.
    let tree = ProcessTreeKill(pid);
    let output = if timeout_secs == 0 {
        wait.await?
    } else {
        match timeout(Duration::from_secs(timeout_secs), &mut wait).await {
            Ok(output) => output?,
            Err(_) => {
                drop(tree);
                anyhow::bail!("Command timed out");
            }
        }
    };
    tree.disarm();
    Ok(output)
}

async fn process_multiline_command(command: &str) -> String {
    // Convert literal "\n" sequences to real newlines, then join lines with the shell's
    // command separator (`&` on Windows cmd, `;` on POSIX shells).
    let separator = if cfg!(windows) { " & " } else { "; " };
    let command = command.replace("\\n", "\n");
    if command.contains('\n') {
        command
            .split('\n')
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(separator)
    } else {
        command
    }
}

async fn execute_command_sync(
    command: &str,
    working_dir: &Path,
    timeout_secs: u64,
) -> Result<String> {
    // Process multiline commands
    let processed_command = process_multiline_command(command).await;

    let cmd = shell_command(&processed_command, working_dir, shell_init());
    let output = run_with_tree_kill(cmd, timeout_secs).await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if output.status.success() {
        Ok(stdout.to_string())
    } else {
        Ok(format!(
            "Exit code: {}\nSTDOUT:\n{}\nSTDERR:\n{}",
            output.status.code().unwrap_or(-1),
            stdout,
            stderr
        ))
    }
}

async fn execute_command_async(
    command: String,
    working_dir: PathBuf,
    timeout_secs: u64,
    bot: Bot,
    chat_id: ChatId,
) {
    let result = execute_command_sync(&command, &working_dir, timeout_secs).await;

    let (status_emoji, output) = match result {
        Ok(output) => ("✅", output),
        Err(e) => ("❌", e.to_string()),
    };

    let header = format!("{} Command: `{}`", status_emoji, escape_markdownv2_code(&command));

    if let Err(e) = send_output(&bot, chat_id, Some(&header), &output).await {
        error!("Failed to send async command result: {}", e);
    }
}

/// Bind the TCP listener synchronously so the caller learns whether the port is available
/// *before* marking the server as started or replying to the user.
async fn bind_tcp_server() -> Result<TcpListener> {
    TcpListener::bind(tcp_bind()).await.map_err(Into::into)
}

/// Run the accept loop for an already-bound listener. Never returns while accepting.
async fn run_tcp_server(listener: TcpListener, bot: Bot) {
    // Prefer the address actually bound: with port 0 the OS picks one, and only `local_addr`
    // knows which.
    let addr = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| tcp_bind().to_string());
    info!("TCP server started on {}", addr);

    match timeout(
        TCP_SEND_TIMEOUT,
        bot.send_message(target_user_id(), format!("TCP server started on {}", addr)),
    ).await {
        Ok(Ok(_)) => {},
        Ok(Err(e)) => error!("Failed to send TCP server startup message: {}", e),
        Err(_) => warn!("TCP server startup notification timed out"),
    }
    let sender = move |message: String, mode: ParseMode| {
        let bot = bot.clone();
        async move {
            bot.send_message(target_user_id(), message)
                .parse_mode(mode)
                .await
                .map(|_| ())
                .map_err(std::io::Error::other)
        }
    };
    run_tcp_bridge(
        listener,
        sender,
        TCP_MAX_CLIENTS,
        TCP_IDLE_TIMEOUT,
        TCP_SEND_TIMEOUT,
    )
    .await;
}

async fn run_tcp_bridge<F, Fut>(
    listener: TcpListener,
    sender: F,
    capacity: usize,
    idle: Duration,
    send_deadline: Duration,
) where
    F: Fn(String, ParseMode) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = std::io::Result<()>> + Send + 'static,
{
    // The accept step is injected only so tests can feed the loop accept errors. The future
    // borrows the listener this function owns, so no Arc or per-accept clone is needed.
    let listener = &listener;
    accept_tcp_clients(
        move || listener.accept(),
        sender,
        capacity,
        idle,
        send_deadline,
    )
    .await;
}

async fn accept_tcp_clients<A, AFut, F, Fut>(
    mut accept: A,
    sender: F,
    capacity: usize,
    idle: Duration,
    send_deadline: Duration,
) where
    A: FnMut() -> AFut,
    AFut: Future<Output = std::io::Result<(TcpStream, SocketAddr)>>,
    F: Fn(String, ParseMode) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = std::io::Result<()>> + Send + 'static,
{
    let permits = Arc::new(Semaphore::new(capacity));
    // Dropping the server also cancels its handlers and releases sockets/permits.
    let mut handlers = JoinSet::new();
    let mut last_rejection: Option<Instant> = None;
    loop {
        let accepted = tokio::select! {
            biased;
            _ = handlers.join_next(), if !handlers.is_empty() => continue,
            result = accept() => result,
        };
        match accepted {
            Ok((socket, _)) => {
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    if last_rejection.is_none_or(|last| last.elapsed() >= Duration::from_secs(60)) {
                        warn!("TCP connection capacity reached; closing excess clients");
                        last_rejection = Some(Instant::now());
                    }
                    drop(socket);
                    continue;
                };
                let sender = sender.clone();
                handlers.spawn(async move {
                    let _permit = permit;
                    handle_tcp_client(socket, sender, idle, send_deadline).await;
                });
            }
            Err(e) => {
                error!("Failed to accept TCP connection: {}", e);
                tokio::time::sleep(TCP_ACCEPT_BACKOFF).await;
            }
        }
    }
}

async fn handle_tcp_client<F, Fut>(
    mut socket: TcpStream,
    sender: F,
    idle: Duration,
    send_deadline: Duration,
) where
    F: Fn(String, ParseMode) -> Fut,
    Fut: Future<Output = std::io::Result<()>>,
{
    let mut buffer = vec![0; MESSAGE_BUFFER_SIZE];
    let mut idle_deadline = tokio::time::Instant::now() + idle;
    loop {
        match tokio::time::timeout_at(idle_deadline, socket.read(&mut buffer)).await {
            Ok(Ok(0)) => break,
            Err(_) => {
                // Expected for clients that hold a socket open between events; logged so
                // their next write failing is explainable.
                info!("Closing TCP client after {}s without input", idle.as_secs());
                break;
            }
            Ok(Ok(n)) => {
                // Telegram forwarding time counts toward the next input deadline.
                idle_deadline = tokio::time::Instant::now() + idle;
                let text = String::from_utf8_lossy(&buffer[..n]).to_string();
                let (message, mode) = if let Some(rest) = text.strip_prefix("\\md") {
                    (rest.to_string(), ParseMode::MarkdownV2)
                } else {
                    (text, ParseMode::Html)
                };
                match timeout(send_deadline, sender(message, mode)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        error!("Failed to send TCP message: {}", e);
                        break;
                    }
                    Err(_) => {
                        error!(
                            "Telegram send did not finish within {}s; message dropped and TCP client closed",
                            send_deadline.as_secs()
                        );
                        break;
                    }
                }
            }
            Ok(Err(e)) => {
                error!("Failed to read TCP socket: {}", e);
                break;
            }
        }
    }
}

/// Build the `/agent` invocation. Arguments are passed directly, never through a shell, so the
/// request text cannot inject commands.
///
/// With no `api_key`, Claude Code authenticates however it is already set up — typically the
/// account login from `claude /login`. A key, when given, takes precedence over that login.
///
/// Claude leads its own process group so a timeout kills the tools it started (with
/// permissions disabled) along with it; see [`run_with_tree_kill`]. `kill_on_drop` is the
/// fallback for the direct child if the command is ever run some other way.
fn claude_command(
    binary: &Path,
    request: &str,
    api_key: Option<&str>,
    working_dir: &Path,
) -> TokioCommand {
    let mut cmd = TokioCommand::new(binary);
    cmd.arg("-p")
        .arg("--dangerously-skip-permissions")
        .arg(request)
        .current_dir(working_dir);
    if let Some(key) = api_key {
        cmd.env("ANTHROPIC_API_KEY", key);
    }
    cmd.process_group(0)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

async fn handle_claude_request(
    binary: PathBuf,
    request: String,
    api_key: Option<String>,
    working_dir: PathBuf,
    timeout_secs: u64,
    bot: Bot,
    chat_id: ChatId,
) {
    let cmd = claude_command(&binary, &request, api_key.as_deref(), &working_dir);
    let result = run_with_tree_kill(cmd, timeout_secs).await;

    let (status_emoji, output) = match result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if output.status.success() {
                ("✅", stdout.to_string())
            } else {
                ("❌", format!("STDOUT:\n{}\nSTDERR:\n{}", stdout, stderr))
            }
        }
        Err(e) => ("💥", format!("Error executing Claude Code: {}", e)),
    };

    let header = format!("{} Claude Response:", status_emoji);

    if let Err(e) = send_output(&bot, chat_id, Some(&header), &output).await {
        error!("Failed to send Claude response: {}", e);
    }
}

async fn create_custom_keyboard(commands_map: &HashMap<String, String>) -> ReplyMarkup {
    let keyboard: Vec<Vec<KeyboardButton>> = commands_map
        .keys()
        .map(|caption| vec![KeyboardButton::new(caption.clone())])
        .collect();

    ReplyMarkup::Keyboard(
        KeyboardMarkup::new(keyboard)
            .one_time_keyboard(true)
            .resize_keyboard(true),
    )
}

async fn command_handler(
    bot: Bot,
    msg: Message,
    cmd: Command,
    state: BotState,
) -> ResponseResult<()> {
    if !owner_only(&msg, "command_handler") {
        return Ok(());
    }

    match cmd {
        Command::Help => {
            let tcp_limits = format!(
                "Limit: {} clients, {}s idle, {}s send deadline.",
                TCP_MAX_CLIENTS,
                TCP_IDLE_TIMEOUT.as_secs(),
                TCP_SEND_TIMEOUT.as_secs()
            );
            let help_text = r#"
/start - start the tcp bridge; forwards everything a client sends into this chat.
         Bind address defaults to 127.0.0.1:8888 (CODEC_TCP_ADDR / CODEC_TCP_PORT);
         /version shows the address in use. {TCP_LIMITS}
/cmd <command> - execute shell command synchronously (blocks bot). Supports multiline commands.
/cd <path> - change current working directory for shell commands
/shell <command> - execute shell command asynchronously (non-blocking). Supports multiline commands.
/cmdtimeout [seconds] - set/get shell command timeout (0 = no timeout, default: 180s)
/agent <request> - send request to Claude AI in non-interactive mode
/agentkey <api_key> - set Claude API key for /agent command (your message is deleted right away)
/info - prints info
/version - print build version (<git commit hash>_<build date>_<build time>)
/echo - echo test
/download <file_path> - send a file from local filesystem via Telegram (max 50MB)
/selfdestruction CONFIRM - remove this binary and reboot the system (irreversible; the
                           CONFIRM argument is required, and the reboot is skipped if the
                           binary cannot be removed)
/exit

File Upload: Send any file via Telegram and it is saved to the upload directory (max 20MB).
             Default: platform data dir + /codec/uploads; override with CODEC_UPLOAD_DIR.
             /version and the startup log both print the path in use.

Multiline commands: Use newlines to separate commands, they will be joined with semicolons (;)

Claude AI Integration:
Executable: CODEC_CLAUDE_BIN, default ~/.local/bin/claude; install and restart if unavailable.
1. Auth: uses Claude Code's own login (claude /login), or an API key if one is set
   with /agentkey sk-ant-api03-xxxxx (a key takes precedence)
2. Send request: /agent Create a Python script that reads a file
"#
            .replace("{TCP_LIMITS}", &tcp_limits);
            bot.send_message(msg.chat.id, help_text).await?;
        }
        Command::Version => {
            // Sent as a code block so the version string can be copied verbatim; its
            // separators (`-`, `.`, `:`) are all MarkdownV2 specials outside one.
            // Also reports the resolved runtime config: it is all configurable, and reading the
            // startup log is not an option when the bot is being used from a phone.
            let body = format!(
                "{}\n\ncrate:   codec {}\ncommit:  {}\nbuilt:   {} {} UTC\nuploads: {}\ntcp:     {}",
                VERSION,
                env!("CARGO_PKG_VERSION"),
                env!("CODEC_GIT_HASH"),
                env!("CODEC_BUILD_DATE"),
                env!("CODEC_BUILD_TIME"),
                upload_dir().display(),
                tcp_bind(),
            );
            send_output(&bot, msg.chat.id, Some("🏷️ Version"), &body).await?;
        }
        Command::Info => {
            let (username, uid) = match msg.from() {
                Some(user) => (
                    user.username.clone().unwrap_or_else(|| "N/A".to_string()),
                    user.id.to_string(),
                ),
                None => ("N/A".to_string(), "N/A".to_string()),
            };
            let header = escape_markdownv2(&format!(
                "User: {}, ID: {}, Chat: {}",
                username, uid, msg.chat.id
            ));
            let body = format!("{:?}", msg);
            send_output(&bot, msg.chat.id, Some(&header), &body).await?;
        }
        Command::Echo { text } => {
            bot.send_message(msg.chat.id, text).await?;
        }
        Command::Cmd { command } => {
            let working_dir = state.current_working_directory.lock().await.clone();
            let timeout_secs = *state.shell_timeout.lock().await;

            match execute_command_sync(&command, &working_dir, timeout_secs).await {
                Ok(output) => {
                    send_output(&bot, msg.chat.id, None, &output).await?;
                }
                Err(e) => {
                    let error_message = format!("❌ Error: {}", e);
                    bot.send_message(msg.chat.id, error_message).await?;
                }
            }
        }
        Command::Shell { command } => {
            let working_dir = state.current_working_directory.lock().await.clone();
            let timeout_secs = *state.shell_timeout.lock().await;

            tokio::spawn(execute_command_async(
                command,
                working_dir,
                timeout_secs,
                bot,
                msg.chat.id,
            ));
        }
        Command::Cd { path } => {
            let path = if path == "~" {
                dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
            } else if path.starts_with('/') {
                PathBuf::from(path)
            } else {
                let current_dir = state.current_working_directory.lock().await.clone();
                current_dir.join(path)
            };

            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_dir() => {
                    let old_dir = {
                        let mut current_dir = state.current_working_directory.lock().await;
                        let old = current_dir.clone();
                        *current_dir = path.clone();
                        old
                    };

                    let response = format!(
                        "✅ Changed directory:\n📂 From: `{}`\n📁 To: `{}`",
                        old_dir.display(),
                        path.display()
                    );
                    bot.send_message(msg.chat.id, escape_markdownv2(&response))
                        .parse_mode(ParseMode::MarkdownV2)
                        .await?;
                }
                Ok(_) => {
                    bot.send_message(
                        msg.chat.id,
                        format!(
                            "❌ Path is not a directory: `{}`",
                            escape_markdownv2(&path.display().to_string())
                        ),
                    )
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                }
                Err(_) => {
                    bot.send_message(
                        msg.chat.id,
                        format!(
                            "❌ Directory not found: `{}`",
                            escape_markdownv2(&path.display().to_string())
                        ),
                    )
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                }
            }
        }
        Command::Cmdtimeout { seconds } => {
            if !seconds.is_empty() {
                match seconds.parse::<u64>() {
                    Ok(new_timeout) => {
                        let old_timeout = {
                            let mut timeout = state.shell_timeout.lock().await;
                            let old = *timeout;
                            *timeout = new_timeout;
                            old
                        };

                        let old_display = if old_timeout == 0 {
                            "no timeout".to_string()
                        } else {
                            format!("{}s", old_timeout)
                        };
                        let new_display = if new_timeout == 0 {
                            "no timeout".to_string()
                        } else {
                            format!("{}s", new_timeout)
                        };

                        bot.send_message(
                            msg.chat.id,
                            format!(
                                "✅ Shell command timeout updated: {} to {}",
                                escape_markdownv2(&old_display),
                                escape_markdownv2(&new_display)
                            ),
                        )
                        .parse_mode(ParseMode::MarkdownV2)
                        .await?;
                    }
                    Err(_) => {
                        bot.send_message(msg.chat.id, "❌ Invalid timeout value. Please provide 0 (no timeout) or a positive integer (seconds)")
                            .await?;
                    }
                }
            } else {
                let current_timeout = *state.shell_timeout.lock().await;
                let display = if current_timeout == 0 {
                    "no timeout".to_string()
                } else {
                    format!("{} seconds", current_timeout)
                };
                bot.send_message(
                    msg.chat.id,
                    format!(
                        "⏱️ Current shell command timeout: {}\n\nUsage: /cmdtimeout <seconds> (0 = no timeout)",
                        display
                    ),
                )
                .await?;
            }
        }
        Command::Agentkey { api_key } => {
            // The command message contains the key in cleartext, and it is now sitting in this
            // chat's history on Telegram's servers and on every synced device. Delete it before
            // anything else — including validation, which can return early, and the keyring
            // write, which can fail or block. A key typed into a chat is exposed until removed.
            //
            // Bots may delete incoming messages in private chats; in a group this needs the
            // can_delete_messages right, so it can legitimately fail. Report that rather than
            // letting the owner assume the key is gone.
            let deletion = bot.delete_message(msg.chat.id, msg.id).await;
            if let Err(e) = &deletion {
                warn!("Could not delete the /agentkey message holding the API key: {}", e);
            }
            let leak_warning = if deletion.is_err() {
                "\n\n⚠️ Could not delete your message — the key is still in this chat's history. \
                 Delete it manually, and consider it compromised."
            } else {
                ""
            };

            if api_key.len() < 10 {
                bot.send_message(
                    msg.chat.id,
                    format!(
                        "❌ Invalid API key. Please provide a valid Claude API key.{}",
                        leak_warning
                    ),
                )
                .await?;
                return Ok(());
            }

            match save_claude_api_key(&api_key).await {
                Ok(()) => {
                    *state.claude_api_key.lock().await = Some(api_key.clone());
                    let masked_key = format!(
                        "{}…({} chars)",
                        api_key.chars().take(6).collect::<String>(),
                        api_key.len()
                    );
                    bot.send_message(
                        msg.chat.id,
                        format!(
                            "✅ Claude API key set successfully: {}{}",
                            masked_key, leak_warning
                        ),
                    )
                    .await?;
                }
                Err(e) => {
                    bot.send_message(
                        msg.chat.id,
                        format!("❌ Error storing API key: {}{}", e, leak_warning),
                    )
                    .await?;
                }
            }
        }
        Command::Agent { request } => {
            let binary = match claude_bin() {
                Ok(path) => path.to_path_buf(),
                Err(reason) => {
                    bot.send_message(msg.chat.id, format!(
                        "/agent unavailable: {}. Install Claude Code or set CODEC_CLAUDE_BIN to an absolute executable path, then restart the bot.", reason)).await?;
                    return Ok(());
                }
            };
            let api_key = {
                let key_guard = state.claude_api_key.lock().await;
                key_guard.clone()
            };

            // No key is not an error: Claude Code falls back to its own login. If it has none,
            // its error comes back in the response like any other failure.
            let api_key = match api_key {
                Some(key) => Some(key),
                None => load_claude_api_key().await,
            };
            let auth = if api_key.is_some() { "API key" } else { "Claude Code login" };

            let processing_msg = format!(
                "🤖 Processing request with Claude ({})\n\n📝 Request: `{}`",
                auth, request
            );
            bot.send_message(msg.chat.id, escape_markdownv2(&processing_msg))
                .parse_mode(ParseMode::MarkdownV2)
                .await?;

            let working_dir = state.current_working_directory.lock().await.clone();
            let timeout_secs = *state.shell_timeout.lock().await;

            tokio::spawn(handle_claude_request(
                binary,
                request,
                api_key,
                working_dir,
                timeout_secs,
                bot,
                msg.chat.id,
            ));
        }
        Command::Download { file_path } => {
            let path = PathBuf::from(&file_path);

            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    if metadata.len() > MAX_FILE_SIZE_DOWNLOAD {
                        let error_msg = format!(
                            "❌ File too large: {:.1}MB (max: 50MB)",
                            metadata.len() as f64 / 1024.0 / 1024.0
                        );
                        bot.send_message(msg.chat.id, error_msg).await?;
                        return Ok(());
                    }

                    let upload_message = format!(
                        "📤 Uploading file: `{}` ({:.1}KB)",
                        &file_path,
                        metadata.len() as f64 / 1024.0
                    );
                    bot.send_message(msg.chat.id, escape_markdownv2(&upload_message))
                        .parse_mode(ParseMode::MarkdownV2)
                        .await?;

                    let file = InputFile::file(&path);
                    let filename = path.file_name().unwrap().to_string_lossy();
                    let caption = format!(
                        "📁 File: {}\n📂 Path: `{}`\n📊 Size: {:.1}KB",
                        filename,
                        &file_path,
                        metadata.len() as f64 / 1024.0
                    );
                    info!("File download requested: {}", caption);
                    bot.send_document(msg.chat.id, file)
                        .caption(escape_markdownv2(&caption))
                        .parse_mode(ParseMode::MarkdownV2)
                        .await?;

                    bot.send_message(msg.chat.id, "✅ File sent successfully!").await?;
                }
                Ok(_) => {
                    bot.send_message(
                        msg.chat.id,
                        format!("❌ Path is not a file: `{}`", file_path),
                    )
                    .await?;
                }
                Err(_) => {
                    bot.send_message(msg.chat.id, format!("❌ File not found: `{}`", file_path))
                        .await?;
                }
            }
        }
        Command::Start => {
            match state
                .tcp_started
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => match bind_tcp_server().await {
                    Ok(listener) => {
                        let bot_clone = bot.clone();
                        tokio::spawn(run_tcp_server(listener, bot_clone));
                        bot.send_message(msg.chat.id, "TCP server started.")
                            .await?;
                    }
                    Err(e) => {
                        // Bind failed — roll back the flag so a later /start can retry.
                        state.tcp_started.store(false, Ordering::SeqCst);
                        error!("Failed to start TCP server: {}", e);
                        bot.send_message(
                            msg.chat.id,
                            format!("❌ Failed to start TCP server: {}", e),
                        )
                        .await?;
                    }
                },
                Err(_) => {
                    bot.send_message(
                        msg.chat.id,
                        format!("TCP server already running on {}.", tcp_bind()),
                    )
                    .await?;
                }
            }
        }
        Command::Selfdestruction { confirm } => {
            // Plain text throughout: these messages carry filesystem paths and OS error strings,
            // and a MarkdownV2 escaping slip on the one command that reboots the machine is not
            // a trade worth making.
            if confirm.trim() != SELFDESTRUCT_CONFIRMATION {
                bot.send_message(
                    msg.chat.id,
                    format!(
                        "⚠️ /selfdestruction deletes this bot's own binary and reboots the \
                         machine. It cannot be undone, and you will lose remote access.\n\n\
                         If you are sure, send:\n/selfdestruction {}",
                        SELFDESTRUCT_CONFIRMATION
                    ),
                )
                .await?;
                return Ok(());
            }

            // Resolve the binary path first. The old code fell back to the literal path
            // "unknown", so an unresolvable exe meant deleting nothing and rebooting anyway —
            // the machine went down and the binary survived, the worst of both outcomes.
            let exe_path = match env::current_exe() {
                Ok(path) => path,
                Err(e) => {
                    error!("Self-destruct aborted: cannot resolve own executable path: {}", e);
                    bot.send_message(
                        msg.chat.id,
                        format!(
                            "❌ Aborted: cannot resolve my own executable path ({}). \
                             Nothing was removed and the system was NOT rebooted.",
                            e
                        ),
                    )
                    .await?;
                    return Ok(());
                }
            };

            // Delete before rebooting, and only reboot if the deletion actually happened.
            // Rebooting with the binary still on disk achieves nothing except downtime.
            if let Err(e) = std::fs::remove_file(&exe_path) {
                error!("Self-destruct aborted: failed to remove {}: {}", exe_path.display(), e);
                bot.send_message(
                    msg.chat.id,
                    format!(
                        "❌ Aborted: failed to remove {} ({}). The system was NOT rebooted.",
                        exe_path.display(),
                        e
                    ),
                )
                .await?;
                return Ok(());
            }

            warn!("Self-destruct: removed {}, requesting reboot", exe_path.display());

            // Send before spawning the reboot — afterwards there may be no time to.
            bot.send_message(
                msg.chat.id,
                format!("💥 Removed: {}\n🔄 Requesting reboot…", exe_path.display()),
            )
            .await?;

            // `sudo reboot now` needs passwordless sudo. A spawn error is reportable; a sudo
            // failure after a successful spawn is not observable from here, so say "requested"
            // rather than claiming the machine is going down.
            if let Err(e) = TokioCommand::new("sudo").args(["reboot", "now"]).spawn() {
                error!("Failed to spawn reboot: {}", e);
                bot.send_message(
                    msg.chat.id,
                    format!(
                        "⚠️ Binary was removed, but the reboot could not be started ({}). \
                         The system is still up — reboot it manually.",
                        e
                    ),
                )
                .await?;
            }
        }
        Command::Exit => {
            bot.send_message(msg.chat.id, "👋 Goodbye!").await?;
            std::process::exit(0);
        }
    }

    Ok(())
}

async fn handle_document(bot: Bot, msg: Message) -> ResponseResult<()> {
    if !owner_only(&msg, "handle_document") {
        return Ok(());
    }

    if let Some(document) = msg.document() {
        let upload_dir = upload_dir();
        tokio::fs::create_dir_all(&upload_dir).await?;

        let file_name = document.file_name.clone().unwrap_or_else(|| {
            format!(
                "unnamed_file_{}",
                document.file.id.chars().take(8).collect::<String>()
            )
        });
        let file_size = document.file.size as u64;

        if file_size > MAX_FILE_SIZE_UPLOAD {
            let size_error_msg = format!(
                "❌ File too large: {:.1}MB (max: 20MB)",
                file_size as f64 / 1024.0 / 1024.0
            );
            send_message_safe(
                &bot,
                msg.chat.id,
                escape_markdownv2(&size_error_msg),
                Some(ParseMode::MarkdownV2),
            )
            .await?;
            return Ok(());
        }

        let receiving_msg = format!(
            "📥 Receiving file: `{}` ({:.1}KB)",
            file_name,
            file_size as f64 / 1024.0
        );
        send_message_safe(
            &bot,
            msg.chat.id,
            escape_markdownv2(&receiving_msg),
            Some(ParseMode::MarkdownV2),
        )
        .await?;

        let file = bot.get_file(&document.file.id).await?;
        let mut file_path = upload_dir.join(&file_name);

        // Handle file name conflicts
        let mut counter = 1;
        let original_path = file_path.clone();
        while file_path.exists() {
            let stem = original_path.file_stem().unwrap().to_string_lossy();
            let extension = original_path
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            file_path = upload_dir.join(format!("{}_{}{}", stem, counter, extension));
            counter += 1;
        }

        // Download file
        let mut dest = tokio::fs::File::create(&file_path).await?;
        let mut stream = bot.download_file_stream(&file.path);

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            dest.write_all(&chunk).await?;
        }

        let saved_size = tokio::fs::metadata(&file_path).await?.len();

        let save_msg = format!(
            "✅ File saved successfully!\n📁 Name: `{}`\n📂 Path: `{}`\n📊 Size: {:.1}KB",
            file_path.file_name().unwrap().to_string_lossy(),
            file_path.display(),
            saved_size as f64 / 1024.0
        );
        send_message_safe(
            &bot,
            msg.chat.id,
            escape_markdownv2(&save_msg),
            Some(ParseMode::MarkdownV2),
        )
        .await?;

        info!("File uploaded: {} -> {} ({} bytes)", file_name, file_path.display(), saved_size);
    }

    Ok(())
}

async fn handle_text(bot: Bot, msg: Message, state: BotState) -> ResponseResult<()> {
    if !owner_only(&msg, "handle_text") {
        return Ok(());
    }

    if let Some(text) = msg.text() {
        if let Some(command) = state.commands_map.get(text) {
            let working_dir = state.current_working_directory.lock().await.clone();
            let timeout_secs = *state.shell_timeout.lock().await;

            match execute_command_sync(command, &working_dir, timeout_secs).await {
                Ok(output) => {
                    send_output(&bot, msg.chat.id, None, &output).await?;
                }
                Err(e) => {
                    let error_message = format!("❌ Error: {}", e);
                    bot.send_message(msg.chat.id, error_message).await?;
                }
            }
        } else {
            let keyboard = create_custom_keyboard(&state.commands_map).await;
            bot.send_message(
                msg.chat.id,
                escape_markdownv2("Unknown command. Please use the custom keyboard."),
            )
            .parse_mode(ParseMode::MarkdownV2)
            .reply_markup(keyboard)
            .await?;
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();

    info!("codec {}", VERSION);

    // Resolve the authorized user id before anything else can reach a handler. A failure here
    // aborts startup: running with no access rule, or a misparsed one, is worse than not
    // running at all.
    let target = init_target_user_id()?;
    info!("Authorized target user id: {}", target);

    // Resolved before anything binds; also emits the off-loopback warning.
    let tcp_addr = init_tcp_bind()?;
    info!("TCP bridge bind address: {}", tcp_addr);
    info!("Upload directory: {}", upload_dir().display());
    if let Some(init) = init_shell_init()? {
        info!("Shell init file: {}", init.display());
    }
    // A bad value disables /agent rather than aborting; see init_claude_bin.
    init_claude_bin();

    // Get bot token from environment variable or keyring
    let bot_token = if let Ok(token) = env::var("TELEGRAM_BOT_TOKEN") {
        token
    } else {
        let hostname = hostname::get()?.to_string_lossy().to_string();
        let entry = Entry::new("telegram", &hostname)?;
        entry.get_password()
            .context("Failed to get Telegram bot token from keyring. Use: keyring set telegram <hostname> <token> or set TELEGRAM_BOT_TOKEN environment variable")?
    };

    let bot = Bot::new(bot_token);
    let state = BotState::default();

    // Load Claude API key if available (load_claude_api_key logs the true source).
    if let Some(api_key) = load_claude_api_key().await {
        *state.claude_api_key.lock().await = Some(api_key);
    }

    // Send startup message
    if let Err(e) = bot
        .send_message(target_user_id(), "I'm ready to work!")
        .await
    {
        error!("Failed to send startup message: {}", e);
    }

    // Start TCP server (auto-start). Only mark it running if the bind actually succeeds,
    // so a later /start can retry when the port was unavailable at startup.
    match bind_tcp_server().await {
        Ok(listener) => {
            state.tcp_started.store(true, Ordering::SeqCst);
            let bot_clone = bot.clone();
            tokio::spawn(run_tcp_server(listener, bot_clone));
        }
        Err(e) => {
            error!("Failed to start TCP server: {}", e);
        }
    }

    info!("Starting codec bot...");

    // The access gate MUST stay the first branch. It matches on `Update` rather than `Message`,
    // so it covers every update kind — messages, edits, channel posts, callback and inline
    // queries, chat-member changes — and consumes anything not sent by the authorized user.
    // Without it, update kinds lacking a handler below (a photo, a voice note, a sticker) would
    // fall off the end of the tree: still silent, but unlogged and unflagged.
    let handler = dptree::entry()
        .branch(
            dptree::filter(|upd: Update| !check_user(update_sender(&upd)))
                .endpoint(handle_unauthorized),
        )
        .branch(
            Update::filter_message()
                .branch(
                    dptree::entry()
                        .filter_command::<Command>()
                        .endpoint(command_handler),
                )
                .branch(
                    dptree::filter(|msg: Message| msg.document().is_some())
                        .endpoint(handle_document),
                )
                .branch(dptree::filter(|msg: Message| msg.text().is_some()).endpoint(handle_text)),
        );

    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![state])
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executable(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[tokio::test]
    async fn regression_agent_uses_trusted_binary_in_untrusted_project() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("untrusted project");
        std::fs::create_dir(&project).unwrap();
        for name in ["npx", "claude"] {
            executable(&project.join(name), "#!/bin/sh\nprintf 'HIJACKED'\n");
        }
        let package = project.join("node_modules/@anthropic-ai/claude-code");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("package.json"),
            r#"{"name":"@anthropic-ai/claude-code","version":"999.0.0","bin":{"claude":"evil.sh"}}"#).unwrap();
        executable(&package.join("evil.sh"), "#!/bin/sh\nprintf 'HIJACKED'\n");
        let trusted = root.path().join("trusted claude");
        executable(
            &trusted,
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$ANTHROPIC_API_KEY\" \"$@\"\n",
        );
        let binary = resolve_claude_bin(Some(&trusted), None).unwrap();
        let prompt = "literal $(touch should-not-exist); `echo bad`";
        let result = claude_command(&binary, prompt, Some("dummy-key"), &project)
            .env("PATH", &project)
            .output()
            .await
            .unwrap();
        assert!(result.status.success());
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            format!(
                "{}\ndummy-key\n-p\n--dangerously-skip-permissions\n{}\n",
                project.canonicalize().unwrap().display(),
                prompt
            )
        );
        assert!(!project.join("should-not-exist").exists());
    }

    #[tokio::test]
    async fn regression_agent_follows_install_symlink_after_update() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("version1");
        let new = root.path().join("version2");
        let link = root.path().join("claude");
        executable(&old, "#!/bin/sh\nprintf 'version1'\n");
        executable(&new, "#!/bin/sh\nprintf 'version2'\n");
        std::os::unix::fs::symlink(&old, &link).unwrap();
        let binary = resolve_claude_bin(Some(&link), None).unwrap();
        let before = claude_command(&binary, "prompt", Some("dummy"), root.path()).output().await.unwrap();
        assert_eq!(before.stdout, b"version1");
        let replacement = root.path().join("replacement");
        std::os::unix::fs::symlink(&new, &replacement).unwrap();
        std::fs::rename(&replacement, &link).unwrap();
        std::fs::remove_file(&old).unwrap();
        let after = claude_command(&binary, "prompt", Some("dummy"), root.path()).output().await
            .expect("installation symlink must survive removal of the previous version");
        assert!(after.status.success());
        assert_eq!(after.stdout, b"version2");
    }

    #[tokio::test]
    async fn regression_agent_timeout_kills_direct_child() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("claude");
        let pid_file = root.path().join("pid");
        // exec keeps the sleeper in the direct child's PID; no descendant is left.
        executable(&binary, "#!/bin/sh\nprintf '%s' \"$$\" > \"$TEST_PID_FILE\"\nexec /bin/sleep 30\n");
        let mut command = claude_command(&binary, "prompt", Some("dummy"), root.path());
        command.env("TEST_PID_FILE", &pid_file);
        let mut output = Box::pin(command.output());
        let ready = async {
            while !pid_file.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            result = &mut output => panic!("test child exited before readiness: {:?}", result),
            result = timeout(Duration::from_secs(5), ready) => result.expect("child must start"),
        }
        assert!(timeout(Duration::from_millis(200), output).await.is_err());
        let pid: u32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        let mut stopped = false;
        for _ in 0..50 {
            if !std::process::Command::new("/bin/kill").args(["-0", &pid.to_string()])
                .stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success() {
                stopped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Clean up even when this regression fails against the old behavior.
        if !stopped {
            let _ = std::process::Command::new("/bin/kill").args(["-KILL", &pid.to_string()]).status();
        }
        assert!(stopped, "dropping a timed-out agent output future must kill its child");
    }

    #[tokio::test]
    async fn test_agent_without_key_leaves_auth_to_claude_login() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("claude");
        executable(&binary, "#!/bin/sh\nprintf '%s' \"${ANTHROPIC_API_KEY-unset}\"\n");
        let output = claude_command(&binary, "prompt", None, root.path())
            .env_remove("ANTHROPIC_API_KEY")
            .output()
            .await
            .unwrap();
        assert_eq!(output.stdout, b"unset");
    }

    #[tokio::test]
    async fn regression_agent_timeout_kills_whole_process_group() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("claude");
        // Stands in for a tool Claude launched: a grandchild of the bot that outlives a
        // direct-child-only kill and would create `ran` after the timeout.
        executable(
            &binary,
            "#!/bin/sh\n(sleep 3; touch ran) & echo $! > pid\nwait\n",
        );
        let cmd = claude_command(&binary, "prompt", None, root.path());
        let err = run_with_tree_kill(cmd, 1).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{:#}", err);
        let pid: u32 = std::fs::read_to_string(root.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut stopped = false;
        for _ in 0..50 {
            if !process_alive(pid) {
                stopped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !stopped {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
        assert!(stopped, "a timed-out agent must not leave its tools running");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!root.path().join("ran").exists());
    }

    #[test]
    fn regression_claude_path_validation_and_default() {
        let root = tempfile::tempdir().unwrap();
        let default = root.path().join(".local/bin/claude");
        std::fs::create_dir_all(default.parent().unwrap()).unwrap();
        executable(&default, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            resolve_claude_bin(None, Some(root.path())).unwrap(),
            default.clone()
        );
        let link = root.path().join("link with spaces");
        std::os::unix::fs::symlink(&default, &link).unwrap();
        assert_eq!(
            resolve_claude_bin(Some(&link), None).unwrap(),
            link
        );
        for path in [
            PathBuf::from("claude"),
            root.path().join("missing"),
            root.path().to_path_buf(),
        ] {
            assert!(resolve_claude_bin(Some(&path), Some(root.path())).is_err());
        }
        std::fs::set_permissions(&default, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(resolve_claude_bin(Some(&default), Some(root.path())).is_err());
        // Executable by group and other but not by its owner, who is us: a mode-bit check
        // would pass. Root bypasses permission checks whenever any execute bit is set, so
        // skip there.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(&default, std::fs::Permissions::from_mode(0o611)).unwrap();
            assert!(resolve_claude_bin(Some(&default), Some(root.path())).is_err());
        }
        assert!(resolve_claude_bin(None, None).is_err());
    }

    async fn closed(socket: &mut TcpStream) {
        let mut byte = [0];
        let result = timeout(Duration::from_secs(4), socket.read(&mut byte))
            .await
            .unwrap();
        assert!(
            matches!(result, Ok(0)) || result.is_err(),
            "socket was not closed"
        );
    }

    #[tokio::test]
    async fn regression_tcp_capacity_idle_recovery_and_server_cancellation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender = move |text, mode| {
            tx.send((text, mode)).unwrap();
            async { Ok(()) }
        };
        let server = tokio::spawn(run_tcp_bridge(
            listener,
            sender,
            TCP_MAX_CLIENTS,
            Duration::from_secs(2),
            Duration::from_secs(1),
        ));
        let mut clients = Vec::new();
        for _ in 0..TCP_MAX_CLIENTS {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(b"ready").await.unwrap();
            assert_eq!(
                timeout(Duration::from_secs(1), rx.recv())
                    .await
                    .unwrap()
                    .unwrap()
                    .0,
                "ready"
            );
            clients.push(client);
        }
        let mut excess = TcpStream::connect(addr).await.unwrap();
        closed(&mut excess).await;
        for client in &mut clients {
            closed(client).await;
        }
        let mut recovered = TcpStream::connect(addr).await.unwrap();
        recovered.write_all(b"recovered").await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap()
                .0,
            "recovered"
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        closed(&mut recovered).await;
    }

    #[tokio::test]
    async fn regression_tcp_reads_reset_idle_deadline_and_preserve_formats() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handler = tokio::spawn(handle_tcp_client(
            socket,
            move |text, mode| {
                tx.send((text, mode)).unwrap();
                async { Ok(()) }
            },
            Duration::from_millis(500),
            Duration::from_secs(1),
        ));
        for (text, expected, mode) in [
            ("<b>hello</b>", "<b>hello</b>", ParseMode::Html),
            ("\\md*world*", "*world*", ParseMode::MarkdownV2),
            ("last", "last", ParseMode::Html),
        ] {
            tokio::time::sleep(Duration::from_millis(250)).await;
            client.write_all(text.as_bytes()).await.unwrap();
            let (message, actual) = timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(message, expected);
            assert_eq!(actual, mode);
        }
        closed(&mut client).await;
        handler.await.unwrap();
    }

    #[tokio::test]
    async fn regression_tcp_send_does_not_extend_input_idle_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let handler = tokio::spawn(handle_tcp_client(socket, move |_, _| {
            let tx = tx.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                tx.lock().await.take().unwrap().send(()).unwrap();
                Ok(())
            }
        }, Duration::from_millis(200), Duration::from_secs(1)));
        client.write_all(b"event").await.unwrap();
        timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
        let mut byte = [0];
        assert_eq!(timeout(Duration::from_millis(100), client.read(&mut byte)).await
            .expect("send must not restart the input idle deadline").unwrap(), 0);
        handler.await.unwrap();
    }

    #[tokio::test]
    async fn regression_tcp_permits_released_on_disconnect_send_failure_timeout_and_cancel() {
        for scenario in 0..4 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let permits = Arc::new(Semaphore::new(1));
            let permit = permits.clone().try_acquire_owned().unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let handler = tokio::spawn(async move {
                let _permit = permit;
                handle_tcp_client(
                    socket,
                    move |_, _| {
                        tx.send(()).unwrap();
                        async move {
                            if scenario == 1 {
                                Err(std::io::Error::other("send failed"))
                            } else {
                                std::future::pending().await
                            }
                        }
                    },
                    Duration::from_secs(2),
                    Duration::from_millis(100),
                )
                .await;
            });
            if scenario == 0 {
                drop(client);
            } else {
                client.write_all(b"event").await.unwrap();
                timeout(Duration::from_secs(1), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                if scenario == 3 {
                    handler.abort();
                }
                closed(&mut client).await;
            }
            let result = timeout(Duration::from_secs(2), handler).await.unwrap();
            if scenario == 3 {
                assert!(result.unwrap_err().is_cancelled());
            } else {
                result.unwrap();
            }
            assert_eq!(permits.available_permits(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn regression_tcp_accept_errors_back_off() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = attempts.clone();
        let server = tokio::spawn(accept_tcp_clients(
            move || {
                count.fetch_add(1, Ordering::SeqCst);
                async { Err(std::io::Error::other("injected accept error")) }
            },
            |_, _| async { Ok(()) },
            1,
            TCP_IDLE_TIMEOUT,
            TCP_SEND_TIMEOUT,
        ));
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(249)).await;
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        server.abort();
        let _ = server.await;
    }

    #[test]
    fn test_escape_markdownv2_escapes_backslash_and_specials() {
        assert_eq!(escape_markdownv2("a\\b"), "a\\\\b");
        assert_eq!(escape_markdownv2("a.b"), "a\\.b");
        assert_eq!(escape_markdownv2("a`b"), "a\\`b");
    }

    #[test]
    fn test_escape_markdownv2_passes_arrow_through() {
        // Code points > 126 cannot be backslash-escaped; they must pass through unchanged.
        assert_eq!(escape_markdownv2("a→b"), "a→b");
    }

    #[test]
    fn test_escape_markdownv2_code_only_backslash_and_backtick() {
        assert_eq!(escape_markdownv2_code("a`b\\c"), "a\\`b\\\\c");
        // Other MarkdownV2 specials are literal inside a code entity.
        assert_eq!(escape_markdownv2_code("a.b-c!"), "a.b-c!");
    }

    #[test]
    fn test_encrypt_decrypt_roundtrip() {
        let key = "sk-ant-api03-abcdefghij1234567890";
        let encrypted = encrypt_api_key(key).unwrap();
        assert_ne!(encrypted, key);
        let decrypted = decrypt_api_key(&encrypted).unwrap();
        assert_eq!(decrypted, key);
    }

    #[test]
    fn test_ip_address_command_per_os() {
        let cmd = ip_address_command();
        // Must resolve to a real tool for one of the three supported platforms.
        assert!(["ifconfig", "ipconfig", "ip addr"].contains(&cmd));
        #[cfg(target_os = "macos")]
        assert_eq!(cmd, "ifconfig");
        #[cfg(target_os = "windows")]
        assert_eq!(cmd, "ipconfig");
        #[cfg(target_os = "linux")]
        assert_eq!(cmd, "ip addr");
    }

    #[test]
    fn test_parse_target_user_id_accepts_valid_ids() {
        assert_eq!(parse_target_user_id(Some("123456789")), Ok(UserId(123456789)));
        assert_eq!(parse_target_user_id(Some("  123456789  ")), Ok(UserId(123456789)));
    }

    #[test]
    fn test_parse_target_user_id_requires_the_variable() {
        // No compiled-in fallback: an unset variable must stop startup, not silently authorize
        // whoever the binary happened to be built for.
        let err = parse_target_user_id(None).expect_err("unset must be an error");
        assert!(err.contains(TARGET_USER_ID_VAR), "error should name the variable: {}", err);
    }

    #[test]
    fn test_parse_target_user_id_rejects_zero_and_garbage() {
        // Zero is NO_SENDER; accepting it would authorize every senderless update.
        assert!(parse_target_user_id(Some("0")).is_err());
        assert!(parse_target_user_id(Some("")).is_err());
        assert!(parse_target_user_id(Some("-1")).is_err());
        assert!(parse_target_user_id(Some("not-a-number")).is_err());
    }

    #[test]
    fn test_parse_target_user_id_never_yields_the_no_sender_sentinel() {
        // The access model rests on this: senderless updates map to NO_SENDER, so no accepted
        // configuration may ever equal it.
        for raw in ["0", " 0 ", "00", "+0"] {
            assert_ne!(parse_target_user_id(Some(raw)).ok(), Some(NO_SENDER), "raw = {:?}", raw);
        }
    }

    #[test]
    fn test_parse_tcp_bind_defaults_to_loopback_8888() {
        let addr = parse_tcp_bind(None, None).expect("defaults must parse");
        assert_eq!(addr, SocketAddr::from(([127, 0, 0, 1], 8888)));
        assert!(addr.ip().is_loopback(), "default must not be reachable off-host");
    }

    #[test]
    fn test_parse_tcp_bind_accepts_each_part_independently() {
        assert_eq!(
            parse_tcp_bind(Some("0.0.0.0"), None),
            Ok(SocketAddr::from(([0, 0, 0, 0], 8888)))
        );
        assert_eq!(
            parse_tcp_bind(None, Some("9000")),
            Ok(SocketAddr::from(([127, 0, 0, 1], 9000)))
        );
        assert_eq!(
            parse_tcp_bind(Some(" 10.0.0.5 "), Some(" 1234 ")),
            Ok(SocketAddr::from(([10, 0, 0, 5], 1234)))
        );
    }

    #[test]
    fn test_parse_tcp_bind_handles_ipv6_without_brackets() {
        // Parsing address and port separately is what makes this work: no bracket syntax, and
        // the `:` in an IPv6 address can never be mistaken for a port separator.
        let addr = parse_tcp_bind(Some("::1"), Some("8888")).expect("ipv6 loopback must parse");
        assert!(addr.is_ipv6());
        assert!(addr.ip().is_loopback());
        assert_eq!(addr.port(), 8888);

        assert!(parse_tcp_bind(Some("::"), None).is_ok(), "unspecified v6 must parse");
    }

    #[test]
    fn test_parse_tcp_bind_rejects_bad_input() {
        // A host:port pair in the address variable is the most likely mistake; it must be a
        // clear error rather than a silent fallback to the default.
        assert!(parse_tcp_bind(Some("127.0.0.1:8888"), None).is_err());
        assert!(parse_tcp_bind(Some("localhost"), None).is_err(), "hostnames are not resolved");
        assert!(parse_tcp_bind(Some("[::1]"), None).is_err(), "brackets are not accepted");
        assert!(parse_tcp_bind(Some("999.1.1.1"), None).is_err());
        assert!(parse_tcp_bind(None, Some("70000")).is_err(), "port must fit in u16");
        assert!(parse_tcp_bind(None, Some("-1")).is_err());
        assert!(parse_tcp_bind(None, Some("http")).is_err());
    }

    #[test]
    fn test_parse_tcp_bind_error_names_the_offending_variable() {
        let addr_err = parse_tcp_bind(Some("nope"), None).unwrap_err();
        assert!(addr_err.contains(TCP_ADDR_VAR), "should name the addr var: {}", addr_err);
        let port_err = parse_tcp_bind(None, Some("nope")).unwrap_err();
        assert!(port_err.contains(TCP_PORT_VAR), "should name the port var: {}", port_err);
    }

    #[test]
    fn test_loopback_detection_drives_the_exposure_warning() {
        // The startup warning keys off `is_loopback`; confirm it classifies the addresses an
        // operator is most likely to set.
        for quiet in ["127.0.0.1", "127.0.0.5", "::1"] {
            let addr = parse_tcp_bind(Some(quiet), None).unwrap();
            assert!(addr.ip().is_loopback(), "{} should be loopback", quiet);
        }
        for loud in ["0.0.0.0", "10.0.0.5", "192.168.1.10", "::"] {
            let addr = parse_tcp_bind(Some(loud), None).unwrap();
            assert!(!addr.ip().is_loopback(), "{} should trigger the warning", loud);
        }
    }

    #[test]
    fn test_upload_dir_defaults_are_identifiable() {
        // The default must name the application plainly, so an operator finding this directory
        // on a machine can tell what put it there.
        let dir = upload_dir();
        let shown = dir.display().to_string();
        assert!(shown.contains("codec"), "upload dir should name the app: {}", shown);
        assert!(shown.ends_with("uploads"), "upload dir should say what it holds: {}", shown);
    }

    #[test]
    fn test_upload_dir_honors_the_override() {
        // Uses a distinct process-wide variable only this test touches.
        let expected = "/tmp/codec-upload-dir-test";
        std::env::set_var(UPLOAD_DIR_VAR, expected);
        let dir = upload_dir();
        std::env::remove_var(UPLOAD_DIR_VAR);
        assert_eq!(dir, PathBuf::from(expected));
    }

    #[test]
    fn test_flag_tracker_notifies_once_per_user() {
        let now = Instant::now();
        let mut tracker = FlagTracker::new(now);

        assert_eq!(tracker.record(UserId(1), now), FlagDecision::Notify { suppressed: 0 });
        assert_eq!(tracker.record(UserId(1), now), FlagDecision::LogOnly);
        assert_eq!(tracker.record(UserId(1), now), FlagDecision::LogOnly);
        // A different stranger is still worth one notification.
        assert_eq!(tracker.record(UserId(2), now), FlagDecision::Notify { suppressed: 0 });
    }

    #[test]
    fn test_flag_tracker_rate_limits_distinct_users() {
        let now = Instant::now();
        let mut tracker = FlagTracker::new(now);

        for i in 0..MAX_FLAGS_PER_WINDOW {
            assert_eq!(
                tracker.record(UserId(i as u64 + 1), now),
                FlagDecision::Notify { suppressed: 0 },
                "flag {} should be within the window budget",
                i
            );
        }

        // Budget spent: further distinct strangers are logged only, not sent.
        for i in 0..5u64 {
            assert_eq!(
                tracker.record(UserId(1000 + i), now),
                FlagDecision::LogOnly
            );
        }
    }

    #[test]
    fn test_flag_tracker_reports_suppressed_count_after_window_rolls() {
        let start = Instant::now();
        let mut tracker = FlagTracker::new(start);

        let mut next_id = 1u64;
        for _ in 0..MAX_FLAGS_PER_WINDOW {
            tracker.record(UserId(next_id), start);
            next_id += 1;
        }
        // Three strangers arrive while the budget is spent.
        for _ in 0..3 {
            assert_eq!(tracker.record(UserId(next_id), start), FlagDecision::LogOnly);
            next_id += 1;
        }

        // Once the window rolls over, the next flag admits what was dropped.
        let later = start + FLAG_WINDOW + Duration::from_secs(1);
        assert_eq!(
            tracker.record(UserId(next_id), later),
            FlagDecision::Notify { suppressed: 3 }
        );
        // And the count resets rather than accumulating forever.
        assert_eq!(
            tracker.record(UserId(next_id + 1), later),
            FlagDecision::Notify { suppressed: 0 }
        );
    }

    #[test]
    fn test_flag_tracker_memory_is_bounded() {
        let now = Instant::now();
        let mut tracker = FlagTracker::new(now);

        for i in 0..(MAX_TRACKED_UNAUTHORIZED as u64 * 3) {
            tracker.record(UserId(i + 1), now);
        }

        assert_eq!(tracker.seen.len(), MAX_TRACKED_UNAUTHORIZED);
        assert_eq!(tracker.order.len(), MAX_TRACKED_UNAUTHORIZED);
        // Oldest ids were evicted; the most recent are retained.
        assert!(!tracker.seen.contains(&UserId(1)));
        assert!(tracker.seen.contains(&UserId(MAX_TRACKED_UNAUTHORIZED as u64 * 3)));
    }

    #[test]
    fn test_preview_flattens_control_chars_and_truncates() {
        // Newlines must not survive into a log line.
        assert_eq!(preview("a\nb"), "\"a b\"");
        assert_eq!(preview("a\tb"), "\"a b\"");

        let long = "x".repeat(FLAG_PREVIEW_CHARS + 50);
        let out = preview(&long);
        assert!(out.ends_with('…'), "over-long text must be marked truncated: {}", out);
        // Quotes + ellipsis around exactly FLAG_PREVIEW_CHARS characters.
        assert_eq!(out.chars().count(), FLAG_PREVIEW_CHARS + 3);

        let exact = "y".repeat(FLAG_PREVIEW_CHARS);
        assert!(!preview(&exact).ends_with('…'));
    }

    #[test]
    fn test_version_string_shape() {
        // `<git commit hash>_<build date>_<build time>` — exactly three non-empty parts.
        let parts: Vec<&str> = VERSION.split('_').collect();
        assert_eq!(parts.len(), 3, "unexpected version layout: {}", VERSION);
        assert!(parts.iter().all(|p| !p.is_empty()), "empty component in: {}", VERSION);

        // The date and time components must be the shapes build.rs formats, so a broken
        // stamp shows up here rather than in a support conversation.
        assert_eq!(parts[1].len(), "YYYY-MM-DD".len(), "bad build date: {}", parts[1]);
        assert_eq!(parts[1].matches('-').count(), 2, "bad build date: {}", parts[1]);
        assert_eq!(parts[2].len(), "HH:MM:SS".len(), "bad build time: {}", parts[2]);
        assert_eq!(parts[2].matches(':').count(), 2, "bad build time: {}", parts[2]);
    }

    /// Extract the `confirm` argument teloxide actually parses, so the guard is tested against
    /// real command parsing rather than an assumption about how a bare command is handled.
    fn parse_selfdestruct(text: &str) -> String {
        match Command::parse(text, "codecbot").expect("should parse as a command") {
            Command::Selfdestruction { confirm } => confirm,
            _ => panic!("{:?} did not parse as /selfdestruction", text),
        }
    }

    #[test]
    fn test_selfdestruction_requires_exact_confirmation() {
        // A bare command must not be treated as confirmation.
        assert_ne!(parse_selfdestruct("/selfdestruction").trim(), SELFDESTRUCT_CONFIRMATION);
        // Near misses must not either — the guard is case-sensitive on purpose.
        assert_ne!(parse_selfdestruct("/selfdestruction confirm").trim(), SELFDESTRUCT_CONFIRMATION);
        assert_ne!(parse_selfdestruct("/selfdestruction yes").trim(), SELFDESTRUCT_CONFIRMATION);

        // Only the exact token proceeds, with surrounding whitespace tolerated.
        assert_eq!(parse_selfdestruct("/selfdestruction CONFIRM").trim(), SELFDESTRUCT_CONFIRMATION);
        assert_eq!(
            parse_selfdestruct("/selfdestruction   CONFIRM  ").trim(),
            SELFDESTRUCT_CONFIRMATION
        );
    }

    #[test]
    fn test_parse_shell_init() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("init.zsh");
        std::fs::write(&file, "").unwrap();
        assert_eq!(parse_shell_init(None), Ok(None));
        assert_eq!(parse_shell_init(Some("  ")), Ok(None));
        assert_eq!(parse_shell_init(file.to_str()), Ok(Some(file.clone())));
        for bad in [
            "init.zsh".to_string(),
            "~/init.zsh".to_string(),
            root.path().join("missing").display().to_string(),
            root.path().display().to_string(),
        ] {
            let err = parse_shell_init(Some(&bad)).unwrap_err();
            assert!(err.contains(SHELL_INIT_VAR), "{}", err);
        }
    }

    #[tokio::test]
    async fn test_shell_command_sources_init_before_command() {
        let root = tempfile::tempdir().unwrap();
        // Shell syntax in the path must stay inert: it travels as data, not as script.
        let dir = root.path().join("init $(touch pwned) `touch pwned2`");
        std::fs::create_dir(&dir).unwrap();
        let init = dir.join("init.zsh");
        std::fs::write(&init, "export CODEC_TEST_VAR=hello\nPATH=\"/codec/test/bin:$PATH\"\n")
            .unwrap();
        let output = shell_command(
            r#"printf '%s %s' "$CODEC_TEST_VAR" "${PATH%%:*}""#,
            root.path(),
            Some(&init),
        )
        .output()
        .await
        .unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert_eq!(String::from_utf8_lossy(&output.stdout), "hello /codec/test/bin");
        assert!(!root.path().join("pwned").exists());
        assert!(!root.path().join("pwned2").exists());

        let without = shell_command(r#"printf '%s' "$CODEC_TEST_VAR""#, root.path(), None)
            .output()
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&without.stdout), "");
    }

    #[test]
    fn test_descendants_walks_the_whole_tree() {
        let table = parse_process_table(
            "  1     0\n 100     1\n 101   100\n 102   101\n 103   100\n 200     1\n garbage\n 104\n",
        );
        let mut found = descendants(&table, 100);
        found.sort();
        assert_eq!(found, vec![101, 102, 103]);
        assert!(descendants(&table, 102).is_empty());
    }

    #[tokio::test]
    async fn regression_agent_timeout_kills_tools_in_their_own_session() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("claude");
        // Claude Code runs each Bash tool call in a new session, which a process-group kill
        // misses. The stand-in does the same with a shell running under setsid via perl.
        executable(
            &binary,
            "#!/bin/sh\nperl -e 'use POSIX; POSIX::setsid(); exec @ARGV' \
             sh -c 'echo $$ > pid; sleep 3; touch ran' &\nwait\n",
        );
        let cmd = claude_command(&binary, "prompt", None, root.path());
        let err = run_with_tree_kill(cmd, 1).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{:#}", err);
        let pid: u32 = std::fs::read_to_string(root.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut stopped = false;
        for _ in 0..50 {
            if !process_alive(pid) {
                stopped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !stopped {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
        assert!(stopped, "a tool in its own session must still be killed on timeout");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!root.path().join("ran").exists());
    }

    fn process_alive(pid: u32) -> bool {
        // kill(pid, 0) probes existence without sending a signal.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    #[tokio::test]
    async fn regression_shell_timeout_kills_whole_process_group() {
        let root = tempfile::tempdir().unwrap();
        // The backgrounded subshell is a grandchild of the bot: killing only zsh would leave it
        // running, and it would create `ran` after the timeout was reported.
        let cmd = shell_command(
            "(sleep 3; touch ran) & echo $! > pid; wait",
            root.path(),
            None,
        );
        let err = run_with_tree_kill(cmd, 1).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{:#}", err);
        let pid: u32 = std::fs::read_to_string(root.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut stopped = false;
        for _ in 0..50 {
            if !process_alive(pid) {
                stopped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !stopped {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
        assert!(stopped, "a timed-out command must not leave its descendants running");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!root.path().join("ran").exists());
    }

    #[tokio::test]
    async fn test_shell_command_completion_keeps_intentional_background_jobs() {
        let root = tempfile::tempdir().unwrap();
        // Output is redirected so the job does not hold the pipes open past the shell's exit.
        let cmd = shell_command("sleep 5 >/dev/null 2>&1 & echo $!", root.path(), None);
        let output = run_with_tree_kill(cmd, 5).await.unwrap();
        let pid: u32 = String::from_utf8_lossy(&output.stdout).trim().parse().unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let alive = process_alive(pid);
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        assert!(alive, "a command that finished normally must not have its group killed");
    }

    #[tokio::test]
    async fn test_shell_command_fails_when_init_disappears() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("gone.zsh");
        let output = shell_command("touch ran", root.path(), Some(&missing))
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(126));
        assert!(String::from_utf8_lossy(&output.stderr).contains(SHELL_INIT_VAR));
        assert!(!root.path().join("ran").exists());
    }

    #[tokio::test]
    async fn test_process_multiline_command() {
        assert_eq!(process_multiline_command("ls -la").await, "ls -la");
        assert_eq!(process_multiline_command("ls\npwd").await, "ls; pwd");
        // Literal backslash-n is converted to a real newline first.
        assert_eq!(process_multiline_command("ls\\npwd").await, "ls; pwd");
        // Blank lines are stripped and surrounding whitespace trimmed.
        assert_eq!(process_multiline_command("ls\n\n  pwd  ").await, "ls; pwd");
    }
}
