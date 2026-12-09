---
layout: default
title: OxideGram Documentation
---

# OxideGram Documentation

[Overview](#overview) | [Quick Start](#quick-start) | [CLI Reference](#command-line-interface) | [Session Vault](#session-vault-and-encryption) | [Logging System](#dual-layer-logging-system) | [API Reference](api.html) | [Filters](filters.html) | [Examples](examples.html)

---

## Overview

OxideGram is an asynchronous, high-performance Telegram userbot engine written in Rust with an embedded Lua 5.4 scripting environment. It provides a declarative event model, human interaction simulation (including inline and reply keyboard clicks), a finite state machine dialog engine (`ox.flow`), multi-account session management with hardware-bound encryption, and an offline dry-run simulator.

---

## Quick Start

### 1. Create a Bot Script

Create a script file in `data/bots/echo.lua` (or generate one using `oxidegram template new echo --kind echo`):

```lua
ox.on_message({ commands = "echo", incoming = true }, function(event)
    event:reply("Hello from OxideGram userbot! 🚀", {
        parse_mode = "markdown",
        delay = 0.5,
    })
end)
```

### 2. Launch the Engine

```bash
# Execute a specific bot script
oxidegram run echo

# Or test the script offline in the interactive simulator
oxidegram sim data/bots/echo.lua

# Or launch the interactive terminal selection menu
oxidegram
```

---

## Command-Line Interface

OxideGram provides a command-line interface powered by `clap` v4:

```text
Usage: oxidegram [OPTIONS] [COMMAND]

Commands:
  run       Run a specific bot script
  sim       Test a bot script locally in offline Dry-Run simulator [aliases: test-bot]
  check     Validate syntax of bot scripts and integrity of saved sessions
  cluster   Launch a concurrent multi-session bot cluster
  session   Manage Telegram sessions and hardware-bound encryption vault
  template  Generate ready-to-run bot script templates
  help      Print this message or the help of the given subcommand(s)

Options:
  -v, --verbose              Enable verbose diagnostic logs in the terminal
  -q, --quiet                Suppress all non-error output in the terminal
      --password <PASSWORD>  Master decryption password (or set via OXIDEGRAM_PASSWORD env)
  -h, --help                 Print help
  -V, --version              Print version
```

### Common Commands

| Purpose | Command |
| :--- | :--- |
| **Run bot** | `oxidegram run hello` |
| **Run bot with specific phone** | `oxidegram run hello -s +1234567890` |
| **Run offline simulator** | `oxidegram sim data/bots/hello.lua` |
| **Validate all scripts & sessions** | `oxidegram check` |
| **Launch multi-bot cluster** | `oxidegram cluster --bots bot1,bot2,bot3` |
| **List saved accounts** | `oxidegram session list` |
| **Authorize new account** | `oxidegram session add` |
| **Remove account** | `oxidegram session remove +1234567890` |
| **Unlock hardware vault** | `oxidegram session unlock` |
| **Lock hardware vault** | `oxidegram session lock` |
| **Re-bind vault to this machine** | `oxidegram session rebind` |
| **Re-encrypt sessions (new password)** | `oxidegram session reencrypt` |
| **Export decrypted backup** | `oxidegram session export -o backup.json` |
| **Import & encrypt backup** | `oxidegram session import -f backup.json` |
| **Generate script template** | `oxidegram template new my_dialog --kind flow` |

---

## Session Vault and Encryption

OxideGram protects saved Telegram authorization sessions using authenticated **AES-256-GCM** encryption with **Argon2id** key derivation.

To eliminate repetitive password prompts on trusted machines, OxideGram includes a **Hardware-Bound Device Vault** (`data/.device_vault`):

- **Zero External Dependencies**: Operates seamlessly on headless servers and minimal containers without requiring external keyring daemons (such as DBus or GNOME Keyring).
- **Hardware Probing**:
  - **Windows**: MachineGuid (`HKLM\SOFTWARE\Microsoft\Cryptography`), Motherboard Serial, CPU Identifier, and System Volume Serial.
  - **Linux**: `/etc/machine-id`, CPU model/vendor, Hostname, and SMBIOS DMI tables.
  - **Android (Termux)**: Build fingerprint, hardware SoC name, and application sandbox UID.
- **Automatic Session Selection**: If only one authorized Telegram account is stored, OxideGram automatically selects it on startup without extra menu prompts.
- **Tamper Resistance & Device Migration**: If the session storage or vault file is copied to an unauthenticated or new machine, the hardware fingerprint mismatch prevents automatic decryption and prompts for the master password. Once verified against saved sessions, OxideGram offers to re-bind automatic unlock to the new device so you never have to type the password again on that machine.
- **Proactive Management & Re-encryption**: Dedicated subcommands (`session rebind`, `session reencrypt`, `session export`, `session import`) allow re-binding to new hardware, rotating master encryption passwords across all sessions, and taking decrypted JSON backups for migration.

---

## Dual-Layer Logging System

OxideGram provides a dual-layer logging architecture powered by `tracing` and `tracing-appender`:

1. **Terminal Output (Console)**:
   - High-noise MTProto ping packets and internal transport details are suppressed by default (`grammers_*=warn`).
   - Use `-v` / `--verbose` for detailed diagnostics, `-q` / `--quiet` for warnings and errors only, or set `OXIDEGRAM_LOG` to override the console filter.
2. **File Audit Log**:
   - Detailed logs are written to `data/logs/oxidegram.YYYY-MM-DD.log` with daily rotation (up to 7 files retained).
   - Default file logging records `oxidegram=debug,lua=debug,grammers=info,warn,error`, customizable via `OXIDEGRAM_FILE_LOG`.

---

## Key Features

- **Live Hot-Reload**: Editing and saving `.lua` scripts instantly updates bot logic in memory without disconnecting active MTProto connections.
- **Interactive Offline Simulator**: Test button clicking, regex routing, and dialog state transitions in a local terminal REPL without network connectivity.
- **Dialog State Machine (`ox.flow`)**: Construct complex multi-step dialogs with per-step timeouts, branching conditions, and persistent state.
- **Persistent Key-Value Storage (`ox.storage`)**: Store user preferences, counters, and session states in automatic JSON storage files (`data/storage/`).
- **Interactive Startup Prompts**: Request runtime inputs via interactive terminal select menus (`ox.select`), yes/no confirmations (`ox.confirm`), file path prompts (`ox.file`), and text prompts (`ox.input`).
- **Keyboard Button Automation**: Comprehensive support for inline and reply keyboards (`event.buttons`), with programmatic click execution (`event:click`, `event:click_button`, `ox.click_button`), including MTProto callback data queries and raw JSON payloads.
- **Rich Message Control**: Edit messages (`event:edit`), delete (`event:delete`), apply emoji reactions (`event:react`), pin messages (`event:pin`), and forward (`ox.forward_message`).
- **Media & Stickers**: Send photos, uncompressed files, audio tracks, native voice notes, and Telegram stickers by pack/index, pack/emoji, pack URL, document pointer, or local file (`ox.send_image`, `ox.send_document`, `ox.send_audio`, `ox.send_voice`, `ox.send_sticker`, `event:reply_sticker`).
- **Regex Captures and Background Timers**: Extract positional (`event.matches`) and named captures (`event.captures`), and manage background intervals and timeouts (`ox.set_interval`, `ox.set_timeout`).

---

## IDE Integration and Types

OxideGram includes full **LuaCATS** (Lua Language Server / EmmyLua) type definitions located in `types/oxidegram.d.lua`.

When opening the project in **Zed** (via `.zed/settings.json`), **Visual Studio Code** (with the `sumneko.lua` extension), or **Neovim** (via `.luarc.json`):
- **Autocomplete & Signatures**: Type `ox.` or `event:` to see all available methods, descriptions, parameter types, and inline code examples.
- **Type Checking**: Full diagnostics for configuration tables, message options, and event properties.
- **Zero Configuration Warnings**: Global symbols (`ox`) and string extensions are pre-configured in project settings.

---

## Execution Lifecycle

1. OxideGram discovers script files located inside `data/bots/`.
2. The selected script is evaluated in an isolated Lua 5.4 environment.
3. Startup configuration prompts (`ox.select`, `ox.confirm`, `ox.input`) gather operational parameters if defined.
4. Updates from Telegram are processed asynchronously over MTProto background tasks.
5. Incoming messages matching filter criteria execute registered handler functions.
6. When `.lua` files change on disk, the filesystem watcher automatically reloads handlers without terminating the connection.
7. Execution terminates gracefully on `ox.stop()` or when receiving an interrupt signal (`Ctrl+C`).

---

## Next Steps

- Explore the [API Reference](api.html) for detailed signatures and method examples.
- Review [Message Filters](filters.html) for filter conditions, chat whitelisting, and regex patterns.
- Study [Script Examples](examples.html) for end-to-end automation recipes.
