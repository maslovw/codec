# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
cargo build --release            # optimized build -> ./target/release/codec
cargo test                       # full suite (inline #[cfg(test)] mod in src/main.rs)
cargo test test_flag_tracker     # run one test, or a prefix-matching subset
cargo clippy --all-targets       # expected to be warning-free
```

Running the bot requires `CODEC_TARGET_USER_ID`; it exits non-zero without it. See
`example.env`, which is a template only — the binary has **no dotenv loader**, so it must be
sourced:

```bash
set -a; source .env; set +a
RUST_LOG=info ./target/release/codec
```

`RUST_LOG=info` matters during development: access denials, the resolved upload directory, and
the version stamp are only visible in the log.

## Architecture

Everything lives in `src/main.rs` (~1900 lines), plus `build.rs` for version stamping. There are
no modules — locate code by the symbol names below rather than by file.

### Access control is the load-bearing design

This bot executes arbitrary shell commands for exactly one Telegram user. The access model is
the thing most worth understanding before changing anything.

**The gate branch must stay first in the dispatcher tree** (`main`, near the bottom of the
file). It filters on `Update`, not `Message`:

```rust
dptree::filter(|upd: Update| !check_user(update_sender(&upd)))
    .endpoint(handle_unauthorized)
```

Matching on `Update` is deliberate and load-bearing in two ways:

1. It covers update kinds that have no dedicated handler (photos, voice notes, stickers, edits,
   callback/inline queries, chat-member changes). Filtering on `Message` instead would let those
   fall off the end of the tree — still silent, but unlogged and unflagged.
2. A generic `dptree::filter` reports `observed: full_set()`, which makes teloxide request
   *every* update type from Telegram, including `chat_member` (off by default in the Bot API).
   The gate is what causes those updates to be delivered at all.

Reordering these branches, or narrowing the filter to `Message`, silently breaks both properties.

**Layers below the gate.** `command_handler`, `handle_document`, and `handle_text` each call
`owner_only(&msg, "<name>")`, which is unreachable in a correct tree and logs `BUG: unauthorized
user N reached <handler>`. It exists so a future rewiring turns into a loud log line instead of a
silent security regression. Keep it when adding handlers.

**Never reply to a stranger.** `handle_unauthorized` logs and flags the owner but sends nothing
back, so an unauthorized sender cannot tell whether the bot is running or whether they guessed
the right account. Anything that answers a non-owner defeats the design.

### Identity invariants

- `NO_SENDER = UserId(0)` is the sentinel for updates with no sender. `parse_target_user_id`
  rejects `0` precisely so the authorized id can never collide with it — accepting `0` would
  authorize every senderless update (channel posts above all).
- `target_user_id()` reads a `OnceLock` and **panics if uninitialized**. `main` calls
  `init_target_user_id()` before the dispatcher starts. Any new startup code that needs the id
  must run after that call. `tcp_bind()` / `init_tcp_bind()` follow the same pattern — this is
  the established shape for validated-at-startup config: a pure `parse_*` returning
  `Result<_, String>`, an `init_*` that caches into a `OnceLock` and aborts `main` on error, and
  a bare accessor that panics if called too early.
- There is deliberately no compiled-in default user id: configuration is mandatory and a bad
  value aborts startup. Do not reintroduce a fallback.

### Notification rate limiting

`FlagTracker` decides which denied contacts reach the owner: at most one per distinct user, and
at most `MAX_FLAGS_PER_WINDOW` per `FLAG_WINDOW` overall. Once-per-user alone is no limit against
someone with many throwaway accounts, which is why both exist. Suppressed counts are reported on
the next flag that goes out. Remembered ids are bounded with oldest-first eviction; state is not
persisted, so probing that resumes after a restart is flagged again on purpose.

`record()` takes `now: Instant` as a parameter rather than calling `Instant::now()` internally —
that is what makes the window behavior testable without sleeping. Keep that shape.

### Telegram formatting

Two escaping functions, and using the wrong one produces API errors:

- `escape_markdownv2` — for ordinary text; escapes the full special-character set.
- `escape_markdownv2_code` — for content inside a `` ` ``/```` ``` ```` entity; only backslash
  and backtick are special there.

`send_output` chunks the **raw** body first and escapes each chunk afterwards, so a code fence is
never split mid-escape. It falls back to plain text on a parse-entity error, as does
`send_message_safe`. For attacker-controlled content (the unauthorized-contact flag), send plain
text with no parse mode rather than escaping — there is no reason to hand a hostile payload to a
markup parser.

`preview()` flattens control characters and truncates; use it for anything untrusted that reaches
a log line or a message.

### Version stamping

`build.rs` emits `CODEC_GIT_HASH`, `CODEC_BUILD_DATE`, `CODEC_BUILD_TIME`, which `VERSION`
composes via `concat!(env!(...))` at compile time. The hash gets a `-dirty` suffix from a dirty
working tree and reads `nogit` outside a repository (normal, not an error — it must not fail the
build). `build.rs` emits explicit `rerun-if-changed` for `build.rs`, `src`, and the git
`HEAD`/`refs`; emitting any such directive replaces cargo's default, so `src` has to stay listed
or the stamp goes stale. `chrono` is a build-dependency only.

## Accepted trade-offs — do not "fix" these as bugs

These are documented decisions, not oversights. Changing them needs an explicit request:

- **Access is by user id, not chat id.** Commands issued in a group where the owner is present
  execute, and output goes to that group.
- **The TCP bridge is unauthenticated.** It is send-only, and defaults to `127.0.0.1:8888`.
  `CODEC_TCP_ADDR`/`CODEC_TCP_PORT` may move it off loopback, which widens exposure from local
  processes to the network; that is permitted deliberately and warned about at startup, not
  blocked. Do not add authentication or refuse non-loopback binds without being asked.
- **`/agent` passes `--dangerously-skip-permissions`** to Claude Code, making it as powerful as
  `/shell`.

Known open item, not yet addressed: uploaded filenames are not sanitized against `..` path
traversal in `handle_document` (only the authorized user can upload, so this is
defense-in-depth).

## Conventions

- Comments explain *why*, especially where a choice is security-relevant or counterintuitive.
  Match that density; the codebase is deliberately heavier on rationale than a typical Rust file.
- Destructive commands need an explicit confirmation argument and must abort rather than
  half-complete — see `Command::Selfdestruction`, which refuses to reboot if it cannot resolve or
  remove its own binary.
- Credentials must never reach chat history: `/agentkey` deletes the incoming message before
  validating or storing the key, and reports honestly when the deletion fails.
- Tests are inline in `src/main.rs`. Logic that needs testing is split into a pure function
  (`parse_target_user_id`, `preview`, `FlagTracker::record`) so it can be tested without the
  process environment, a network, or a clock.

## Security enforcement for agent and TCP bridge

`init_claude_bin` resolves `CODEC_CLAUDE_BIN` once at startup (default home +
`.local/bin/claude`) into a `OnceLock`, read through `claude_bin()`. It follows the startup-config
shape above with one deliberate difference: an invalid value disables `/agent` instead of aborting
`main`. Only absolute paths to regular files the effective user can execute (checked with
`faccessat(AT_EACCESS)`, not mode bits) are allowed. Validate the canonical symlink
target, but retain and launch through the configured path so Claude auto-updates work.
Invalid configuration disables `/agent`; there is no project-package or PATH fallback.
Keep executable selection independent of `/cd` and preserve direct argument passing.
`claude_command` makes Claude a process group leader and `handle_claude_request` runs it through
`run_with_tree_kill`, so a timeout kills Claude and every tool it started. The API key is
optional: with none, `ANTHROPIC_API_KEY` is not set and Claude Code uses its own login; a key,
when present, takes precedence.

`CODEC_SHELL_INIT` follows the standard startup-config shape (`parse_shell_init` /
`init_shell_init` / `shell_init()`; an invalid value aborts startup). `shell_command` passes the
path to zsh as an environment variable and sources it from there; never splice it into the
script text. A file that vanishes after startup fails the command with exit 126.
`/cmd`/`/shell` and `/agent` commands lead their own process group (`process_group(0)`) and run
through `run_with_tree_kill`, whose `ProcessTreeKill` guard, on timeout or cancellation, walks
the process tree (via `ps`), SIGSTOPs then SIGKILLs every descendant, and `killpg`s the group.
A group kill alone is not enough: Claude Code starts each Bash tool call in a new session. The
tree can only be walked while the root is alive (orphans are reparented to init), so the guard
must drop before the child handle — keep its declaration after the pinned `wait` future. It is
disarmed on normal exit so deliberate background jobs survive. Use this rather than
`cmd.output()` for anything that runs user commands.

Both TCP startup paths share the same bridge runner. Acquire one of 32 permits before
spawning a handler; close excess sockets immediately. Reads and Telegram sends each have
30-second deadlines. Accept errors back off 250 ms, and capacity warnings are rate limited.
The runner owns handlers with `JoinSet`, so cancellation releases sockets and permits.
Tests use ephemeral loopback sockets and injected senders without Telegram credentials.
