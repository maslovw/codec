# Codec - Rust Telegram Bot

A Rust implementation of the Python codec Telegram bot that provides remote system control capabilities.

## Features

- **Command Execution**: Synchronous (`/cmd`) and asynchronous (`/shell`) shell command execution
- **Directory Management**: Change working directory with `/cd`
- **TCP Server**: Built-in TCP server on localhost:8888 that forwards messages to Telegram
- **File Operations**: Upload/download files via Telegram
- **Claude AI Integration**: Send requests to Claude AI via `/agent` command
- **Secure Credential Storage**: Uses system keyring for storing API keys and bot tokens
- **User Authentication**: Only allows specific user ID to access the bot
- **Custom Keyboard**: Predefined command shortcuts
- **Timeout Control**: Configurable command timeout settings

## Prerequisites

- Rust (latest stable version)
- System keyring support (for credential storage)
- Telegram Bot Token
- (Optional) Claude API key for AI integration

## Installation

1. Clone or navigate to the project directory:
```bash
cd path/to/codec
```

2. Build the project:
```bash
cargo build --release
```

## Configuration

### Set Telegram Bot Token

You can set your Telegram bot token in two ways:

**Option 1: Environment Variable (Recommended for testing)**
```bash
export TELEGRAM_BOT_TOKEN="your_bot_token_here"
```

**Option 2: System Keyring (Recommended for production)**
```bash
# Replace <hostname> with your system hostname and <your_bot_token> with your actual token
keyring set telegram $(hostname) <your_bot_token>
```

Note: If keyring is locked, you may need to unlock it first or use the environment variable method.

### Set Claude API Key (Optional)

For Claude AI integration:

```bash
# Replace <your_claude_api_key> with your actual Claude API key
keyring set claude $(hostname) <your_claude_api_key>
```

Alternatively, you can set the Claude API key through the bot using the `/agentkey` command.

### Configure User ID

Exactly one Telegram user id is authorized, and it is **required** — there is no compiled-in
default, so no build of this bot is bound to any particular person's account:

```bash
export CODEC_TARGET_USER_ID=123456789
```

The bot **refuses to start** if the variable is missing, `0`, or unparsable, exiting non-zero
with an explanation. An access-control setting that falls back to a default is one that gets
forgotten, and the failure mode — a running bot answering to the wrong account — is silent. A
loud startup failure is the better trade.

(`0` is rejected specifically because it is the internal sentinel for "this update has no
sender"; accepting it would authorize every senderless update, channel posts above all.)

**Finding your user ID:** start the bot with any placeholder id, message it, and read the
`user_id=` field from the `DENIED` line it logs under `RUST_LOG=info`. That works because every
unauthorized contact is logged with its sender id — no third-party bot needed. (`/info` also
reports it, but only once you're already authorized.)

> **Note on scope:** access is by user id only. If you invite the bot to a group where the
> authorized user is present and issue commands there, command output is delivered *to that
> group chat*. Only run commands in chats where you're comfortable with the output being visible.

## Usage

### Running the Bot

**With environment variable:**
```bash
TELEGRAM_BOT_TOKEN="your_token" ./target/release/codec
```

**With keyring:**
```bash
./target/release/codec
```

**With logging:**
```bash
RUST_LOG=info TELEGRAM_BOT_TOKEN="your_token" ./target/release/codec
```

### Available Commands

- `/help` - Display help message with all available commands
- `/version` - Show the build version (see below)
- `/info` - Show user information and message details
- `/echo <text>` - Echo the provided text back
- `/cmd <command>` - Execute shell command synchronously (blocks bot)
- `/shell <command>` - Execute shell command asynchronously (non-blocking)
- `/cd <path>` - Change current working directory
- `/cmdtimeout [seconds]` - Set/get shell command timeout (0 = no timeout)
- `/agent <request>` - Send request to Claude AI
- `/agentkey <api_key>` - Set Claude API key (your message is deleted immediately)
- `/download <file_path>` - Send file from filesystem via Telegram (max 50MB)
- `/start` - Start TCP server on localhost:8888
- `/selfdestruction CONFIRM` - Remove the bot executable and reboot the system
- `/exit` - Exit the bot

#### `/selfdestruction`

Irreversible, and it costs you remote access to the machine. Three guards:

1. The literal argument `CONFIRM` is required — case-sensitive. A bare `/selfdestruction`, or
   any other argument, only prints a warning. One mistyped message cannot reboot the box.
2. If the bot cannot resolve its own executable path, it aborts and does **not** reboot.
   (Previously it substituted the literal path `unknown`, deleted nothing, and rebooted anyway
   — the machine went down and the binary survived.)
3. If the deletion fails, it aborts and does **not** reboot. Rebooting with the binary still on
   disk buys nothing but downtime.

The reboot runs `sudo reboot now`, which needs passwordless sudo. If the reboot cannot even be
started you get a message saying so; if `sudo` fails afterwards that is not observable from
inside the bot, which is why the confirmation says "requested" rather than promising a reboot.

### Version

`build.rs` stamps the build identity into the binary at compile time, and `/version` prints it:

```
<git commit hash>_<build date>_<build time>
```

for example `a1b2c3d4e5f6_2026-07-27_14:32:05`. The same string is logged at startup, so
`RUST_LOG=info` tells you which build is running without messaging the bot.

- **Commit hash**: abbreviated to 12 characters. A `-dirty` suffix is appended when the working
  tree had uncommitted changes at build time — a binary built from a dirty tree is not the
  commit it names, and that is precisely when you need to know. Outside a git repository (a
  source tarball, or before `git init`) the component reads `nogit`; this is a normal state and
  does not fail the build.
- **Timestamp**: UTC, so builds from different machines compare directly.

The stamp refreshes whenever `build.rs`, anything under `src/`, or the git `HEAD`/`refs` change.
(The git paths are only watched when a repository exists at build time, so running `git init` in
an already-built tree needs one `touch build.rs` to pick up the hash. A fresh clone is unaffected.)
It is therefore the time the binary was genuinely last rebuilt — repeating `cargo build` with no
changes leaves both the binary and its timestamp alone, which is the honest reading of "build
time".

`chrono` is a build-dependency only, used to format the timestamp; it is not linked into the bot.

### File Operations

- **Upload**: Send any file to the bot via Telegram (max 20MB — the Bot API `getFile` limit).
  Files are saved to the upload directory, which defaults to the platform local data directory:
  `~/.local/share/codec/uploads` on Linux, `~/Library/Application Support/codec/uploads` on
  macOS. Override it with `CODEC_UPLOAD_DIR`. Both `/version` and the startup log print the
  resolved path.
- **Download**: Use `/download <path>` to receive files from the filesystem

### Multiline Commands

Both `/cmd` and `/shell` support multiline commands. Use newlines to separate commands - they will be joined with semicolons.

Example:
```
/shell ls -la
echo "Current directory contents"
pwd
```

### TCP Server

The bot automatically starts a TCP server on `localhost:8888` that forwards received messages to your Telegram chat. You can also manually start it with `/start`.

Messages can be sent with special formatting:
- Regular text: `echo "Hello"`
- Markdown formatted: `\mdHello **world**`

### Claude AI Integration

1. Set your API key: `/agentkey sk-ant-api03-xxxxx`
2. Send requests: `/agent Create a Python script that reads a file`

The bot uses `npx @anthropic-ai/claude-code` for Claude integration.

The `/agentkey` message contains your key in cleartext, so the bot deletes that message before
it does anything else with it — before validating it, and before writing it to the keyring.
Bots can delete incoming messages in private chats; in a group this requires the
`can_delete_messages` right, so it can legitimately fail. When it does, the reply says so
explicitly and tells you to treat the key as compromised, rather than letting you assume it was
cleaned up.

Storing a key in the keyring out of band (see *Set Claude API Key* above) avoids putting it in
a chat at all, and is the better option where it's available.

## Security Features

- **User Authentication**: Only the configured target user id (`CODEC_TARGET_USER_ID`, which is
  mandatory — there is no default) can use the bot. The access check is the first branch of the handler
  tree and matches on `Update`, not `Message`, so it covers *every* update kind — messages,
  edits, channel posts, callback and inline queries, chat-member changes — including kinds with
  no dedicated handler. Anything from a non-owner is consumed there and never reaches a
  command, file, or text handler. The owner-only handlers keep a second, fail-closed check that
  logs a `BUG:` line if the tree is ever rewired so an update slips past the gate.
- **Silence for strangers**: unauthorized senders receive no reply of any kind, so they cannot
  tell whether the bot is running or whether their id is the right one. They are only logged
  and flagged.
- **Audit logging and flagging**: every denied update is logged at `warn` with the update id,
  user id, username, display name, chat id, and a description of what was actually sent (text
  preview, or media kind plus caption). Content is truncated and stripped of control characters
  so a hostile payload cannot forge log lines. The owner additionally gets a Telegram flag,
  rate-limited two ways: at most one per distinct user, and at most 10 per hour overall.
  Attempts dropped by the rate limit are still logged, and the next flag that does go out
  reports how many were suppressed. The set of already-flagged users is bounded at 1024 with
  oldest-first eviction, so a flood of throwaway accounts cannot grow it without end. It is
  deliberately not persisted: probing that resumes after a restart is worth hearing about
  again.
- **Secure Storage**: API keys and tokens are stored in the system keyring. When the keyring is
  unavailable, the Claude API key falls back to a file under `~/.config/codec/`
  (`0700` directory, `0600` file). That file's contents are obfuscated with a hostname-derived
  key — this is **not** cryptographic: the hostname isn't secret, so confidentiality rests
  entirely on the owner-only file permissions.
- **Credential hygiene in chat**: `/agentkey` deletes the message carrying the key before doing
  anything else with it, and tells you when that deletion failed instead of assuming it worked.
- **Confirmation on destructive commands**: `/selfdestruction` requires the exact argument
  `CONFIRM`, and aborts without rebooting if it cannot resolve or remove its own binary.
- **File Size Limits**: Upload (20MB, the `getFile` bot limit) and download (50MB, the
  `sendDocument` bot limit).
- **Timeout Protection**: Configurable command timeouts prevent hanging operations

## Development

### Project Structure

```
src/
├── main.rs          # Main application with all bot functionality
build.rs             # Stamps the commit hash and build timestamp into the binary
Cargo.toml           # Dependencies and project configuration
README.md            # This file
```

### Key Dependencies

- `teloxide` - Telegram bot framework
- `tokio` - Async runtime
- `keyring` - Secure credential storage
- `anyhow` - Error handling
- `futures` - Stream processing for file operations
- `log` + `env_logger` - Logging

### Building

```bash
# Development build
cargo build

# Release build (optimized)
cargo build --release

# Run with logging
RUST_LOG=info cargo run
```

## Differences from Python Version

The Rust implementation maintains functional compatibility with the original Python version while offering:

- **Better Performance**: Native compiled binary with async runtime
- **Memory Safety**: Rust's ownership system prevents common bugs
- **Better Concurrency**: Tokio-based async execution
- **Type Safety**: Compile-time error checking
- **Lower Resource Usage**: More efficient memory and CPU usage

## Troubleshooting

### Common Issues

1. **Bot token not found**: Ensure the token is correctly stored in keyring
2. **Permission denied**: The bot needs appropriate file system permissions
3. **TCP server fails**: Check if port 8888 is available
4. **Claude API errors**: Verify API key and network connectivity

### Logging

Enable detailed logging:
```bash
RUST_LOG=debug cargo run
```

## License

This project follows the same license as the original Python implementation.