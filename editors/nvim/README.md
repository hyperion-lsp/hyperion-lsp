# hyperion.nvim

Java, Kotlin and Groovy in Neovim, powered by the
[Hyperion](https://github.com/hyperion-lsp/hyperion-lsp) language server:
completion, diagnostics, hover, go-to-definition, refactorings, and `▶ Run`
code lenses for `main` methods and tests.

Needs **Neovim 0.11 or newer** and a JDK on `$PATH` or in `$JAVA_HOME`.

## Install

**1. Install the server.**

```sh
brew install hyperion-lsp/tap/hyperion-lsp
```

Without Homebrew, this installs it into `~/.local/bin`:

```sh
curl -LsSf https://github.com/hyperion-lsp/hyperion-lsp/releases/latest/download/hyperion-lsp-installer.sh | sh
```

**2. Install the plugin.** No `setup()` call is needed.

[lazy.nvim](https://github.com/folke/lazy.nvim):

```lua
{ 'hyperion-lsp/hyperion.nvim' }
```

vim.pack (Neovim 0.12):

```lua
vim.pack.add({ 'https://github.com/hyperion-lsp/hyperion.nvim' })
```

<details>
<summary>mini.deps, packer.nvim, vim-plug, native package</summary>

```lua
-- mini.deps
MiniDeps.add('hyperion-lsp/hyperion.nvim')

-- packer.nvim
use 'hyperion-lsp/hyperion.nvim'
```

```vim
" vim-plug
Plug 'hyperion-lsp/hyperion.nvim'
```

```sh
# native package
git clone https://github.com/hyperion-lsp/hyperion.nvim \
  ~/.local/share/nvim/site/pack/hyperion/start/hyperion.nvim
```

</details>

**3. Open a `.java` or `.kt` file.** The server starts on its own. If it does
not, run `:checkhealth hyperion`.

> Other install options (release archives, building from source) are in the
> [server README](https://github.com/hyperion-lsp/hyperion-lsp#install).

## Commands

| Command | |
|---|---|
| `:Hyperion reload` | Re-read the Gradle/Maven model (`hyperion.reloadProject`). |
| `:Hyperion run [name]` | Choose an application run configuration from `.run/*.xml` or `.idea/runConfigurations` and run its `main` in the server's bytecode VM (`hyperion.run`). |
| `:Hyperion test [method]` | Run JUnit 4/5 or `kotlin.test` tests in the current buffer inside Hyperion's in-process VM (`hyperion.runTest`), appending output to `:Hyperion output` and populating the quickfix list on failures. |
| `:Hyperion debug` | Build the `main` method under the cursor and debug it with nvim-dap. `:Hyperion launch` is the same. |
| `:Hyperion hcr` | Reload modified `.class` files into the active nvim-dap JVM session (Hot Code Replace via `redefineClasses`). |
| `:Hyperion codelens` | Run the code lens on the cursor line (`▶ Run` or `▶ Run Test` / `▶ Run Tests`). |
| `:Hyperion output` | Open the server's `window/logMessage` output; the stdout and stderr of a run end up here. |
| `:Hyperion log` | Open Neovim's LSP log. |
| `:Hyperion info` | Show the server binary, version, client, root and nvim-dap status. |

When no server is attached the commands say so instead of failing. Nothing is
bound to a key; for example:

```lua
vim.keymap.set('n', '<leader>cr', '<Cmd>Hyperion codelens<CR>', { desc = 'Hyperion: run main/test' })
vim.keymap.set('n', '<leader>ct', '<Cmd>Hyperion test<CR>', { desc = 'Hyperion: run file tests' })
```

`hyperion.run` and `hyperion.runTest` are executed by the server itself, in its
bytecode VM, without starting a JVM process. They suit fast `main` and unit
test loops; `:Hyperion debug` starts a real JVM.

## Configuration

The defaults work for most projects. To change them, pass options to `setup()`.
With lazy.nvim, put them in `opts`:

```lua
{ 'hyperion-lsp/hyperion.nvim', opts = { codelens = false } }
```

These are the defaults:

```lua
require('hyperion').setup({
  server_path = nil,          -- path to hyperion-lsp; $PATH is searched when nil
  auto_enable = true,         -- false: do not start the server (vim.lsp.enable)
  extra_filetypes = {},       -- added to java, kotlin, groovy; e.g. { 'scala' }
  init_options = nil,         -- LSP initializationOptions
  settings = nil,             -- sent with workspace/didChangeConfiguration
  build_tool_classpath = nil, -- true: let the server run Gradle/Maven (see below)
  codelens = true,            -- show and refresh code lenses ("Run" above main methods)
  dap = true,                 -- register the nvim-dap adapter when nvim-dap is installed
})
```

Anything else goes through Neovim's own API, which `setup()` merges with:

```lua
vim.lsp.config('hyperion', {
  cmd_env = { HYPERION_DEBUG = '1' }, -- verbose server log
  on_attach = function(client, bufnr) end,
})
```

Scala is thin (hover and go-to-definition by name; see the main README) and so
off by default. Add it with `extra_filetypes = { 'scala' }`.

Neovim picks the project root from the nearest `settings.gradle(.kts)`, else the
nearest `.git`, else the nearest `pom.xml` or `build.gradle(.kts)`, so files in a
Gradle submodule attach to the top-level build.

### Letting Hyperion run your build tool

By default Hyperion reads Gradle and Maven projects without executing them and
resolves dependencies from the local caches. Setting `build_tool_classpath = true`
lets it run `./gradlew` or `mvn` to get exact classpaths. **That executes the
project's build scripts and plugins, which is arbitrary code from the
repository.** It is a deliberate opt-in; enable it for projects you trust. It is
sent as `{ hyperion = { buildToolClasspath = true } }` in both
`initializationOptions` and `settings`.

## Debugging

With [nvim-dap](https://github.com/mfussenegger/nvim-dap) installed the plugin
registers `dap.adapters.hyperion` (it runs `hyperion-lsp dap`) and, for `java` and
`kotlin`, two configurations that `:DapContinue` offers:

- **launch the main method in this file** asks the server how to launch the
  method under the cursor (`hyperion.resolveLaunch`), runs the build step it
  returns (`javac`, `gradle` or `mvn`; a failure stops the session with the
  compiler output), and starts the program under the debugger with the classpath
  the server resolved. `:Hyperion debug` starts it directly.
- **attach to a JVM (JDWP)** prompts for a port (default 5005) and attaches to
  `127.0.0.1`, for a JVM started with `-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=5005`.

The launch configuration accepts the adapter's fields if you want to set them
yourself; a configuration with `mainClass` is passed through untouched:

```lua
require('dap').configurations.java = {
  {
    type = 'hyperion',
    request = 'launch',
    name = 'Main with arguments',
    mainClass = 'com.example.Main',
    classpath = vim.fn.getcwd() .. '/build/classes/java/main',
    args = { '--verbose' },
    jvmArgs = { '-Xmx512m' },
    cwd = vim.fn.getcwd(),
    projectRoot = vim.fn.getcwd(),
    env = { FOO = 'bar' },
  },
}
```

Limits: only `main` methods are launched; debugging a test (which the server
describes as a build-tool command plus an attach) is not wired up. Set
`dap = false` to leave nvim-dap alone, or define `dap.adapters.hyperion` yourself
to replace the adapter.

## Troubleshooting

Start with `:checkhealth hyperion` and `:Hyperion info`.

- **Nothing attaches.** The server must be on `$PATH` or in `server_path`, and the
  file's `filetype` must be `java`, `kotlin` or `groovy`. When the binary is missing,
  the first Java, Kotlin or Groovy file shows a warning with the install commands,
  and the server stays off. Check `vim.lsp.is_enabled('hyperion')`.
- **Wrong root, so each submodule starts its own server.** `:Hyperion info` prints the
  root. Override `root_markers` or `root_dir` with `vim.lsp.config('hyperion', ...)`.
- **Missing dependencies, unresolved library symbols.** Build the project once so the
  caches are filled, or see `build_tool_classpath` above.
- **The Run lens does nothing visible.** The result is a short message; the program's
  output is in `:Hyperion output`. Code lenses are supported for Java and Kotlin `main`
  methods and JUnit / `kotlin.test` tests.
- **The server log.** `:Hyperion log` is Neovim's side (set
  `vim.lsp.log.set_level('debug')` for traffic). The server writes its own log to
  `$TMPDIR/hyperion-lsp-<pid>.log`; `HYPERION_DEBUG=1` adds detail.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your
option. The `hyperion-lsp` server binary is separately dual-licensed under
`AGPL-3.0-only` or a commercial license.

## Development

The plugin lives in [`editors/nvim`](https://github.com/hyperion-lsp/hyperion-lsp/tree/main/editors/nvim)
of the main Hyperion repository; please open issues and pull requests there.
[hyperion-lsp/hyperion.nvim](https://github.com/hyperion-lsp/hyperion.nvim) is a read-only mirror
that a scheduled workflow updates from that directory.
