# Nutgram LSP

A [Language Server](https://microsoft.github.io/language-server-protocol/) for the
[Nutgram](https://nutgram.dev) Telegram bot framework, written in Rust.

It runs **next to** your regular PHP language support (PhpStorm, Intelephense, PHP Tools, phpactor...)
and only adds what a generic PHP tool cannot know about Nutgram. It works with every editor that
speaks LSP; ready made clients are provided for **VS Code** and **JetBrains IDEs**.

## Features

### Vanilla Nutgram (always on)

| Feature | Where |
| --- | --- |
| Methods registered with `macro()` / `mixin()` (Macroable) | on `BaseType` and every Telegram type extending it, `Handler` (and `InternalCommand`), `HandlerGroup` |
| Named parameters of the command pattern | `onCommand('start {name} {age}', function (Nutgram $bot, $‸)` suggests `$name`, `$age` (also for `[Cls::class, 'method']`, invokable `Cls::class` and the other pattern based handlers) |
| Error: handler declared after `$bot->run()` | `$bot->run(); $bot->onCommand(...)` (also with the Laravel facade) |
| Declared tags | `getTag('‸')`, `hasTag('‸')`, `removeTag('‸')` (from `tag()` / `tags()`) |
| Conversation steps | `$this->step = '‸'`, `protected ?string $step = '‸'`, `$this->next('‸')` |
| Inline menu | `addButtonRow(InlineKeyboardButton::make(..., callback_data: 'data@‸'))` (only after `@`), `orNext('‸')` |
| Data keys | `setGlobalData` → `getGlobalData`, `setUserData` → `getUserData`, `set` → `get` |

Macros, steps and keys also support **hover** and **go to definition**.

### Laravel (only when `nutgram/laravel` is installed)

| Feature | Where |
| --- | --- |
| Nutgram options | keys of the `config` entry of `config/nutgram.php` (read from the installed `Configuration::fromArray`, with docs) |
| Laravel mixins | `Nutgram::downloadFileToDisk()` and `File::saveToDisk()` when `'mixins' => true` |
| Handlers outside the routes file | with `'routes' => true` (the default) an error is reported for handlers registered outside `routes/telegram.php` (`vendor/` and `tests/` are skipped) |
| Facade | `Telegram::` suggests every public method of `Nutgram` (read from the source, not from the facade phpdoc) and its return type is followed: `Telegram::onCommand(...)->` |

## How it works

* On startup the server indexes the PHP files of the workspace (except `vendor/`, `node_modules/`,
  `storage/`...) plus `vendor/nutgram/nutgram/src` and `vendor/nutgram/laravel/src`, parsing them
  with the [mago](https://github.com/carthage-software/mago) PHP parser (`mago-syntax`) and
  resolving class names with `mago-names`.
* The LSP protocol layer is [tower-lsp-server](https://github.com/tower-lsp-community/tower-lsp-server).
* Open documents are re-indexed on every change; files changed on disk are re-indexed through
  `workspace/didChangeWatchedFiles`.
* Types are inferred from parameter types, `new`, method return types (`@return` too), typed
  properties, `/** @var */` annotations and the facade. An untyped `$bot` is assumed to be `Nutgram`.

## Build

Requirements: a recent stable Rust toolchain (the mago crates follow the latest stable releases).

```bash
cargo build --release          # target/release/nutgram-lsp
cargo test                     # unit and feature tests
./scripts/build.sh             # release build copied to dist/<os>-<arch>/ and to the VS Code client
./scripts/build.sh --clients   # also packages the VS Code extension and the JetBrains plugin
```

The binary speaks LSP over stdio: `nutgram-lsp` (`--stdio` is accepted and ignored).

## Editors

### VS Code

```bash
cd clients/vscode
npm install && npm run compile && npm run package   # nutgram-lsp-0.2.1.vsix
code --install-extension nutgram-lsp-0.2.1.vsix
```

The extension uses `nutgramLsp.serverPath`, then the binary bundled in `server/<os>-<arch>/`,
then `nutgram-lsp` from `PATH`.

### JetBrains (PhpStorm, IntelliJ IDEA Ultimate...)

`clients/jetbrains` is a plugin based on the native LSP API of the IntelliJ Platform (2025.2+).

```bash
cd clients/jetbrains
./gradlew buildPlugin -PlocalIde=/opt/PhpStorm   # build/distributions/nutgram-lsp-jetbrains-0.2.1.zip
```

Install it with *Settings → Plugins → ⚙ → Install Plugin from Disk*. The server path can be set in
*Settings → Tools → Nutgram LSP* (defaults: bundled binary, `NUTGRAM_LSP_PATH`, `PATH`).

Without building the plugin you can also use [LSP4IJ](https://plugins.jetbrains.com/plugin/23257-lsp4ij):
*Settings → Languages & Frameworks → Language Servers → +*, command `/path/to/nutgram-lsp`,
mapping *File name patterns* `*.php`.

### Neovim

```lua
vim.lsp.config('nutgram', {
  cmd = { 'nutgram-lsp' },
  filetypes = { 'php' },
  root_markers = { 'composer.json', '.git' },
})
vim.lsp.enable('nutgram')
```

### Zed

```json
{
  "lsp": { "nutgram-lsp": { "binary": { "path": "/path/to/nutgram-lsp" } } },
  "languages": { "PHP": { "language_servers": ["intelephense", "nutgram-lsp", "..."] } }
}
```

### Helix

```toml
[language-server.nutgram]
command = "nutgram-lsp"

[[language]]
name = "php"
language-servers = ["intelephense", "nutgram"]
```

### Sublime Text (LSP package)

```json
{
  "clients": {
    "nutgram": { "enabled": true, "command": ["nutgram-lsp"], "selector": "embedding.php" }
  }
}
```

## Project layout

```
src/
  main.rs          entry point (stdio)
  server.rs        LSP handlers, workspace scan
  index.rs         workspace index (classes, macros, mixins, tags, keys, commands)
  types.rs         type inference
  context.rs       token based analysis of the code before the cursor
  features.rs      completion, hover, definition
  diagnostics.rs   handlers declared after run()
  laravel.rs       nutgram/laravel integration
  nutgram.rs       framework knowledge (class names, handler names)
  php.rs           mago parser helpers and name resolution
  lexer.rs, line_index.rs
clients/
  vscode/          VS Code extension
  jetbrains/       IntelliJ Platform plugin
```
