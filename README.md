# codec — Telegram bot for remote system control

A Telegram bot, written in Rust, that gives **one** Telegram account remote shell access to the
machine it runs on: run commands, move files in and out, and drive Claude Code, all from a chat.

> **What this is.** A single-user remote administration tool. It executes arbitrary shell
> commands with the privileges of the user running it. Anyone who controls the authorized
> Telegram account, or the bot token, controls the machine. Deploy it accordingly — see
> [Security model](#security-model) for exactly what is and isn't defended.

## Features

- **Command execution** — synchronous (`/cmd`) and asynchronous (`/shell`), with configurable
  timeouts and a persistent working directory (`/cd`)
- **Claude Code integration** — send a prompt with `/agent`
- **File transfer** — upload by sending a file to the chat, download with `/download`
- **TCP bridge** — a local listener on `127.0.0.1:8888` that forwards anything written to it
  into your Telegram chat
- **Single-user access control** — every update kind is gated; strangers get silence, and their
  contact is logged and flagged to you
- **Build provenance** — `/version` reports the exact commit and build time
- **Credential storage** — system keyring, with an owner-only file fallback

## Prerequisites

- Rust (latest stable)
- A Telegram bot token — create one via [@BotFather](https://t.me/BotFather)
- Your numeric Telegram user id (see [Finding your user id](#finding-your-user-id))
- *Optional, for `/agent`:* Node.js with `npx` available, plus a Claude API key
- *Optional:* a working system keyring; without one, credentials come from the environment

## Install

```bash
cargo build --release
```

The binary lands at `./target/release/codec`.

## Configuration

All configuration is by environment variable. [`example.env`](example.env) is a documented
template — copy it and fill in your values:

```bash
cp example.env .env
$EDITOR .env
set -a; source .env; set +a
./target/release/codec
```

The bot does not read `.env` itself (there is no dotenv loader in the binary), so it must be
sourced into the environment as above, or the variables set some other way. `.env` and any other
`*.env` are gitignored; only the template is tracked.

| Variable | Required | Purpose |
|---|---|---|
| `CODEC_TARGET_USER_ID` | **yes** | Numeric Telegram user id of the single authorized user. The bot refuses to start without it. |
| `TELEGRAM_BOT_TOKEN` | yes, unless in keyring | Bot token from @BotFather. Falls back to keyring service `telegram`, key `$(hostname)`. |
| `CODEC_UPLOAD_DIR` | no | Where uploaded files are written. Defaults to the platform local data directory. |
| `CODEC_TCP_ADDR` | no | IP the TCP bridge binds to. Default `127.0.0.1`. |
| `CODEC_TCP_PORT` | no | Port the TCP bridge binds to. Default `8888`. |
| `RUST_LOG` | no | Log level. Use `info` to see access denials and startup detail. |

Invalid values for any of these abort startup with a message naming the offending variable,
rather than falling back to a default.

### Authorized user

Exactly one Telegram user id is authorized, and it is **required** — there is no compiled-in
default, so no build of this bot is bound to any particular person's account:

```bash
export CODEC_TARGET_USER_ID=123456789
```

The bot **refuses to start** if the value is missing, `0`, or unparsable, exiting non-zero with
an explanation. An access-control setting that silently falls back to a default is one that gets
forgotten, and the failure mode — a running bot answering to the wrong account — is invisible. A
loud startup failure is the better trade.

(`0` is rejected specifically because it is the internal sentinel for "this update has no
sender"; accepting it would authorize every senderless update, channel posts above all.)

#### Finding your user id

Start the bot with any placeholder id, send it a message, and read the `user_id=` field from the
`DENIED` line it logs:

```bash
CODEC_TARGET_USER_ID=1 RUST_LOG=info TELEGRAM_BOT_TOKEN="..." ./target/release/codec
# [INFO  codec] Authorized target user id: 1
# [WARN  codec] DENIED update_id=… user_id=123456789 username=@you name="You" chat=123456789 | message: text "hi"
```

Every unauthorized contact is logged with its sender id, so no third-party bot is needed.
`/info` also reports it, but only once you are already authorized.

### Bot token

**Environment variable:**
```bash
export TELEGRAM_BOT_TOKEN="your_bot_token_here"
```

**System keyring** (checked when the variable is unset):
```bash
keyring set telegram $(hostname) <your_bot_token>
```

If the keyring is locked you will need to unlock it first, or use the environment variable.

### Claude API key (optional)

Needed only for `/agent`. Either store it out of band:

```bash
keyring set claude $(hostname) <your_claude_api_key>
```

or set it through the bot with `/agentkey` (see [Claude integration](#claude-integration) for the
caveat that comes with putting a key in a chat).

## Running

`CODEC_TARGET_USER_ID` is mandatory in every case:

```bash
# Token from the environment
CODEC_TARGET_USER_ID=123456789 TELEGRAM_BOT_TOKEN="your_token" ./target/release/codec

# Token from the keyring
CODEC_TARGET_USER_ID=123456789 ./target/release/codec

# With logging (recommended — access denials are only visible here)
CODEC_TARGET_USER_ID=123456789 RUST_LOG=info TELEGRAM_BOT_TOKEN="your_token" ./target/release/codec
```

## Commands

| Command | Description |
|---|---|
| `/help` | List the available commands |
| `/version` | Build version, commit hash, and resolved upload directory |
| `/info` | Your user id, chat id, and the raw message struct |
| `/echo <text>` | Echo text back |
| `/cmd <command>` | Run a shell command synchronously (blocks the bot) |
| `/shell <command>` | Run a shell command asynchronously (non-blocking) |
| `/cd <path>` | Change the working directory used by `/cmd`, `/shell`, and `/agent` |
| `/cmdtimeout [seconds]` | Get or set the command timeout (`0` = none, default 180s) |
| `/agent <request>` | Send a prompt to Claude Code |
| `/agentkey <api_key>` | Set the Claude API key — your message is deleted immediately |
| `/download <path>` | Send a file from the filesystem (max 50MB) |
| `/start` | Start the TCP bridge on `127.0.0.1:8888` |
| `/selfdestruction CONFIRM` | Delete this binary and reboot the machine |
| `/exit` | Stop the bot |

Commands run in a working directory that persists across messages; `/cd` changes it.

### Multiline commands

`/cmd` and `/shell` accept multiple lines, joined with `;` (`&` on Windows). Literal `\n`
sequences are converted to real newlines first, so both of these work:

```
/shell ls -la
echo "Current directory contents"
pwd
```

### `/selfdestruction`

Irreversible, and it costs you remote access to the machine. Three guards:

1. The literal argument `CONFIRM` is required, case-sensitive. A bare `/selfdestruction`, or any
   other argument, only prints a warning. One mistyped message cannot reboot the box.
2. If the bot cannot resolve its own executable path, it aborts and does **not** reboot.
3. If the deletion fails, it aborts and does **not** reboot — rebooting with the binary still on
   disk buys nothing but downtime.

The reboot runs `sudo reboot now`, which needs passwordless sudo. A failure to *start* the reboot
is reported; a `sudo` failure afterwards is not observable from inside the bot, which is why the
message says the reboot was "requested" rather than promising one.

## File transfer

- **Upload** — send any file to the chat (max 20MB, the Bot API `getFile` limit). Files are
  written to the upload directory, which defaults to the platform local data directory:
  `~/.local/share/codec/uploads` on Linux, `~/Library/Application Support/codec/uploads` on
  macOS. Override with `CODEC_UPLOAD_DIR`. Name collisions get a `_1`, `_2`, … suffix rather than
  overwriting. Both `/version` and the startup log print the resolved path.
- **Download** — `/download <path>` sends a file from the filesystem (max 50MB, the
  `sendDocument` limit).

## Claude integration

1. Set the key: `/agentkey sk-ant-api03-xxxxx` (or via keyring, above)
2. Send a prompt: `/agent Create a Python script that reads a file`

The bot shells out to `npx @anthropic-ai/claude-code`, running in the current working directory.

> **`--dangerously-skip-permissions` is passed.** Claude Code runs with its permission prompts
> disabled, so `/agent` can read, write, and execute anything the bot's user can, with no
> per-action confirmation. Treat `/agent` as equivalent in power to `/shell`, and mind which
> directory `/cd` has you in.

**On putting a key in a chat.** The `/agentkey` message contains your key in cleartext, so the
bot deletes that message before doing anything else with it — before validating it, and before
writing it to the keyring. Bots can delete incoming messages in private chats; in a group this
needs the `can_delete_messages` right, so it can legitimately fail. When it does, the reply says
so explicitly and tells you to treat the key as compromised, rather than letting you assume it
was cleaned up. Storing the key in the keyring out of band avoids the exposure entirely and is
the better option where available.

## TCP bridge

A listener forwards whatever is written to it into your Telegram chat — useful for piping
notifications from other local processes. It starts automatically, and `/start` restarts it if
the address was unavailable at boot.

```bash
echo "build finished" | nc 127.0.0.1 8888
```

Prefix a message with `\md` to have it parsed as MarkdownV2; otherwise it is sent as HTML.

**Bind address.** Defaults to `127.0.0.1:8888`, configurable with `CODEC_TCP_ADDR` and
`CODEC_TCP_PORT`. The two are separate variables and parsed independently, so IPv6 needs no
bracket syntax — `CODEC_TCP_ADDR=::1` is written plainly. A `host:port` pair in `CODEC_TCP_ADDR`
is an error, not a silent misparse. Port `0` asks the OS for a free port; the startup log and
`/version` then report the one it actually got.

> **The bridge is unauthenticated.** Any process, and any user, that can reach the bind address
> can write to it and cause a message to appear in your chat as though it came from your bot. It
> is send-only — it cannot execute anything — but do not treat messages arriving through it as
> trustworthy.
>
> On loopback that means any local process. **Binding anywhere else widens this to anyone who
> can route to that address**, so `CODEC_TCP_ADDR=0.0.0.0` on a networked host exposes your
> Telegram chat to the network. This is permitted — a container bridge or VPN interface is a
> legitimate target — but the bot logs a prominent warning at startup whenever the bind address
> is not loopback. Firewall it.

## Version

`build.rs` stamps build identity into the binary at compile time, and `/version` prints it:

```
<git commit hash>_<build date>_<build time>
```

for example `a1b2c3d4e5f6_2026-07-27_14:32:05`. The same string is logged at startup, so
`RUST_LOG=info` tells you which build is running without messaging the bot.

- **Commit hash** — abbreviated to 12 characters. A `-dirty` suffix is appended when the working
  tree had uncommitted changes at build time: a binary built from a dirty tree is not the commit
  it names, and that is precisely when you need to know. Outside a git repository (a source
  tarball) it reads `nogit`, which is a normal state and does not fail the build.
- **Timestamp** — UTC, so builds from different machines compare directly.

The stamp refreshes whenever `build.rs`, anything under `src/`, or git `HEAD`/`refs` change. It
is therefore the time the binary was genuinely last rebuilt — repeating `cargo build` with no
changes leaves both the binary and its timestamp alone, which is the honest reading of "build
time". (Because the git paths are only watched when a repository exists at build time, running
`git init` in an already-built tree needs one `touch build.rs` to pick up the hash. A fresh clone
is unaffected.)

`chrono` is a build-dependency only, used to format the timestamp; it is not linked into the bot.

## Security model

### What is defended

- **Single-user access control.** Only `CODEC_TARGET_USER_ID` can use the bot, and the id is
  mandatory configuration rather than a default. The check is the first branch of the handler
  tree and matches on `Update`, not `Message`, so it covers *every* update kind — messages,
  edits, channel posts, callback and inline queries, chat-member changes — including kinds with
  no dedicated handler. Anything from a non-owner is consumed there and never reaches a command,
  file, or text handler. The owner-only handlers keep a second, fail-closed check that logs a
  `BUG:` line if the tree is ever rewired so an update slips past the gate.
- **Silence for strangers.** Unauthorized senders get no reply of any kind, so they cannot learn
  whether the bot is running or whether they guessed the right account. They are logged and
  flagged, never answered.
- **Audit logging and flagging.** Every denied update is logged at `warn` with the update id,
  user id, username, display name, chat id, and a description of what was actually sent (text
  preview, or media kind plus caption). Content is truncated and stripped of control characters
  so a hostile payload cannot forge log lines. You additionally get a Telegram flag, rate-limited
  two ways: at most one per distinct user, and at most 10 per hour overall. Attempts dropped by
  the rate limit are still logged, and the next flag that goes out reports how many were
  suppressed. The set of already-flagged users is bounded at 1024 with oldest-first eviction, so
  a flood of throwaway accounts cannot grow it without end. It is deliberately not persisted:
  probing that resumes after a restart is worth hearing about again.
- **Credential storage.** Tokens and API keys live in the system keyring. When the keyring is
  unavailable, the Claude API key falls back to a file under the platform config directory
  (`~/.config/codec/` on Linux, `~/Library/Application Support/codec/` on macOS), with a `0700`
  directory and a `0600` file. That file's contents are obfuscated with a hostname-derived key —
  this is **not** cryptography: the hostname isn't secret, so confidentiality rests entirely on
  the owner-only permissions.
- **Credential hygiene in chat.** `/agentkey` deletes the message carrying the key before doing
  anything else with it, and tells you when that deletion failed instead of assuming it worked.
- **Confirmation on destructive commands.** `/selfdestruction` requires an explicit `CONFIRM`
  and aborts without rebooting if it cannot resolve or remove its own binary.
- **Resource limits.** Upload 20MB, download 50MB, and a configurable command timeout (default
  180s) so a hung command doesn't wedge the bot.

### What is not defended

These are known, accepted properties of the design, not oversights:

- **Access is by user id, not by chat.** If the bot is in a group where the authorized user is
  present and you issue a command there, the output is delivered *to that group*. Only run
  commands in chats where you are comfortable with the output being visible.
- **The TCP bridge is unauthenticated** — see above. Any process that can reach the bind address
  can send messages as your bot. It defaults to loopback; moving it off-loopback is allowed and
  warned about, never blocked.
- **`/agent` runs Claude Code with `--dangerously-skip-permissions`** — see above. It is as
  powerful as `/shell`.
- **Full shell access is the point.** There is no command allowlist, sandbox, or audit trail of
  what the authorized user runs. Compromise of the Telegram account or the bot token is
  compromise of the machine.
- **Uploaded filenames are not sanitized** against `..` path traversal. Only the authorized user
  can upload, so this is defense-in-depth that has not been added yet.

## Development

### Project structure

```
src/main.rs      # The entire application
build.rs         # Stamps commit hash and build timestamp into the binary
build.sh         # Convenience release build with setup reminders
example.env      # Documented configuration template
Cargo.toml       # Dependencies and project configuration
```

### Dependencies

| Crate | Role |
|---|---|
| `teloxide` | Telegram bot framework |
| `tokio` | Async runtime |
| `keyring` | System credential storage |
| `dirs` | Platform config/data directory resolution |
| `aes-gcm`, `base64`, `rand` | At-rest obfuscation of the API-key fallback file |
| `hostname` | Keyring key and obfuscation-key derivation |
| `anyhow` | Error handling |
| `futures` | Streaming file downloads |
| `log`, `env_logger` | Logging |
| `chrono` | Build timestamp (build-dependency only) |

### Build and test

```bash
cargo build              # development build
cargo build --release    # optimized build
cargo test               # unit tests
cargo clippy --all-targets
```

The test suite covers MarkdownV2 escaping, the API-key encryption roundtrip, multiline command
joining, authorized-user id parsing, the unauthorized-contact flag tracker (once-per-user, rate
limit, bounded memory), upload directory resolution, the `/selfdestruction` confirmation guard,
and the version string format.

## Troubleshooting

| Symptom | Cause |
|---|---|
| `CODEC_TARGET_USER_ID is not set` at startup | The variable is mandatory. See [Authorized user](#authorized-user). |
| `Failed to get Telegram bot token from keyring` | Set `TELEGRAM_BOT_TOKEN`, or store the token in the keyring and unlock it. |
| Bot ignores you entirely | Your user id doesn't match `CODEC_TARGET_USER_ID`. Run with `RUST_LOG=info` and check the `DENIED` line for the id it actually saw. |
| TCP bridge doesn't start | The bind address is in use. Free it, set `CODEC_TCP_PORT` to something else, and run `/start`. |
| `/agent` fails | Check that `npx` is on `PATH` and the API key is set. |
| `/version` shows `nogit` | Built outside a git repository. Normal for a source tarball. |

Enable detailed logging with `RUST_LOG=debug`.

## License

No license has been chosen yet, which means all rights are reserved by default and others have
no permission to use, copy, or modify this code. Add a `LICENSE` file if you intend it to be
usable by anyone else.
