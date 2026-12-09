# OxideGram

OxideGram is a terminal-first Telegram userbot & automation client written in Rust. It connects directly to Telegram through MTProto (`grammers`) and runs user-defined Lua 5.4 scripts for reactive message handling, multi-step dialog flows, button automation, media/sticker transfers, and multi-session orchestration.

## Features

- **Native Telegram MTProto**: Direct user authorization via login codes and 2FA passwords, powered by `grammers` with automatic `FloodWait` retry handling.
- **Embedded Lua 5.4 Runtime**: No external Lua installation required, with live script Hot-Reload without interrupting active Telegram connections.
- **Declarative Message Filters**: Telethon-like filters for `chats`, `senders`, direction (`incoming`/`outgoing`), chat type (`private`/`group`/`channel`), `has_text`, `commands` (with `@bot` suffix normalization), and compiled regex `pattern` with positional/named capture groups.
- **Dialog State Machine (`ox.flow`)**: Multi-step conversation workflows with per-step matchers, timeouts, session data (`ctx:set`/`ctx:get`), transitions (`ctx:go_to`/`ctx:reset`), and persistent JSON key-value storage (`ox.storage`).
- **Button & Sticker Automation**: Full support for inspecting inline and reply keyboards (`event.buttons`), clicking buttons via text or raw MTProto `callback_data` (`event:click`, `event:click_button`, `ox.click_button`), and sending stickers by pack name/URL + 1-based index or emoji, local files (`.webp`/`.tgs`/`.webm`), or document pointers (`ox.send_sticker`, `event:reply_sticker`).
- **Media & Rich Messaging**: Edit, delete, react, pin, forward messages, simulate typing/upload indicators (`ox.send_typing`), and transfer images, documents, audio, and voice notes.
- **Hardware-Bound Security**: Sessions are encrypted with AES-256-GCM + Argon2id in `data/config.oxide`, paired with an optional hardware-bound local vault (`data/.device_vault`) across Windows, Linux, and Android (Termux).
- **Offline Dry-Run Simulator & Multi-Session Cluster**: Interactive terminal simulator (`oxidegram sim`) to test Lua scripts offline, plus concurrent cluster execution (`oxidegram cluster`) across multiple Telegram accounts.
- **Minimalist Dark-Terminal UI & Diagnostics**: Clean `inquire` menus, syntax checking (`oxidegram check`), script scaffolding (`oxidegram template new`), and daily rotating logs.

## Requirements

To build OxideGram from source, install:

- A Telegram `API_ID` and `API_HASH` from [my.telegram.org](https://my.telegram.org/)
- Rust with Cargo (edition 2024 toolchain)
- A C/C++ build toolchain required by native dependencies (Visual Studio Build Tools on Windows, `build-essential` on Debian/Ubuntu, Xcode Command Line Tools on macOS, or `clang`/`pkg-config` in Android Termux)
- Git

## Download And Install

Prebuilt packages can be downloaded from the repository's **Releases** page when releases are available. Extract the archive and run the `OxideGram` executable from its directory so the adjacent `data/` directory can be used.

To build from source:

```bash
git clone https://github.com/lamefate22/OxideGram
cd OxideGram
cargo build --release
```

The executable is created at:

- Windows: `target/release/OxideGram.exe`
- Linux, macOS, and Termux: `target/release/OxideGram`

You can also start the development build directly:

```bash
cargo run
```

## First Run & CLI Usage

1. Generate a starter script in `data/bots/` or copy one from [`examples/bots/`](examples/bots/):
   ```bash
   oxidegram template new echo --kind echo
   ```
2. Launch `oxidegram` (interactive minimalist menu) or use CLI subcommands directly:
   - `oxidegram run <bot>` — run a script (`-s <phone>` to bind a specific account)
   - `oxidegram cluster [--bots b1,b2]` — run scripts concurrently across saved sessions
   - `oxidegram sim [path/to/bot.lua]` — test a bot offline in the interactive simulator REPL
   - `oxidegram check [path/to/bot.lua]` — verify saved config and validate Lua syntax
   - `oxidegram session <list|add|remove|lock|unlock|rebind|reencrypt|export|import>` — manage accounts, password rotation, and device migration backups
   - `oxidegram template new <name> [--kind echo|buttons|flow|full]` — scaffold a new script
3. On first authorization, enter your phone number, `API_ID`, `API_HASH`, login code (and 2FA password if enabled), plus a master encryption password. On trusted machines, you can store it in the hardware-bound vault (`data/.device_vault`) for passwordless startup, or supply `--password` / `OXIDEGRAM_PASSWORD`.

OxideGram creates runtime files relative to its current working directory:

```text
data/
|-- .device_vault   # Hardware-bound encrypted master password (optional)
|-- bots/           # Lua scripts discovered at startup
|-- logs/           # Daily application logs, kept for seven days
|-- sessions/       # Temporary SQLite sessions (cleaned after encryption)
|-- storage/        # Per-bot persistent ox.storage JSON files
`-- config.oxide    # Account metadata and encrypted session payloads
```

Do not publish `data/config.oxide`, `data/.device_vault`, `data/sessions/`, or decrypted backup files. All sensitive runtime paths are excluded by `.gitignore`.

## Writing A Bot

Create a `.lua` file under `data/bots/` and register message or dialog flow handlers:

```lua
ox.on_message({
    incoming = true,
    commands = { "hello", "hi" }
}, function(event)
    event:reply("Hello from OxideGram!")
end)

ox.on_message({ commands = "sticker", incoming = true }, function(event)
    event:reply_sticker("HotCherry:1")
end)
```

All keys in a filter table are combined with logical AND.

See the [full scripting documentation](docs/index.md) (and [API Reference](docs/api.md), [Message Filters](docs/filters.md), [Cookbook](docs/examples.md)) plus LuaCATS editor type definitions in [`types/oxidegram.d.lua`](types/oxidegram.d.lua) and sample bots in [`examples/bots/`](examples/bots/).

## Logging

Logs are written to `data/logs/oxidegram.YYYY-MM-DD.log` with daily rotation (up to seven files retained). Terminal output stays compact by default, suppressing noisy MTProto transport messages.

Use `--verbose` (`-v`) / `--quiet` (`-q`) flags or set `OXIDEGRAM_LOG` / `OXIDEGRAM_FILE_LOG`:

```bash
# Linux, macOS, or Termux
OXIDEGRAM_LOG=debug cargo run

# PowerShell
$env:OXIDEGRAM_LOG = "debug"
cargo run
```

## Development

OxideGram follows Clean Architecture / hexagonal layering where dependencies point inward toward domain logic:

```text
src/
|-- domain/          # Pure entities, filters, crypto & validation value objects
|-- application/     # Use cases, orchestration, and dependency ports
|-- infrastructure/  # Telegram MTProto, Lua 5.4 engine, crypto vault, storage, logging
|-- presentation/    # CLI parser, minimalist terminal menus, handlers
`-- main.rs          # Composition root wiring adapters to application ports

presentation -> application -> domain
infrastructure -> application -> domain
```

The terminal UI uses `inquire` styled for dark terminals without altering the background. Set `NO_COLOR=1` to disable ANSI prompt colors.

Run standard checks before committing:

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo run -- check
```

The GitHub Pages documentation is stored in `docs/` and deployed by `.github/workflows/pages.yml`. In the GitHub repository settings, select **GitHub Actions** as the Pages source to enable deployment.

## Security Notes

- Session payloads in `data/config.oxide` are encrypted with AES-256-GCM using a key derived from your password via Argon2id.
- When enrolled, `data/.device_vault` wraps the master password using hardware probes so moving files to another device triggers verification rather than silent access; use `session rebind` or `session export`/`import` when migrating hosts.
- Temporary SQLite session files in `data/sessions/` are automatically removed when sessions finish and persist cleanly.
- Passwords, API hashes, and session payloads are not written to application logs.
- Lua scripts execute locally with the capabilities exposed by the embedded runtime; only run scripts you trust.

## License

No license file has been added yet. Until a license is provided, the source remains under its default copyright restrictions.
