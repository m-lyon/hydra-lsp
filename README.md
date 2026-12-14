# Hydrust

A Language Server for [Hydra](https://hydra.cc/) configuration files, written in Rust.

## Features

### Currently Implemented

- ✅ **YAML Parsing**: Extracts `_target_` references and their parameters
- ✅ **Hover Support**: Shows rich information when hovering over `_target_` values:
  - Function signatures with parameter details
  - Class information and docstrings
  - Type annotations
- ✅ **Go to Definition**: Jump from YAML `_target_` to Python source file
- ✅ **Diagnostics**: Parameter validation including:
  - Unknown parameters (unless `**kwargs` present)
  - Missing required parameters
  - Positional-only parameters passed by name instead of through `_args_`
  - Basic `_target_` format validation
  - OmegaConf missing values (`???`)
  - Defaults-list entries that select a config no search path root has, for a file with a declared [context](#contexts)
- ✅ **Semantic Tokens**: Rich syntax highlighting for Hydra configurations:
  - Module path components (namespace tokens)
  - Class, function and method names
  - Parameter keys (parameter tokens)
  - Values (string, number, and property tokens)
- ✅ **Signature Help**: Shows parameter information while typing function arguments

### Planned Features

For a list of planned features and enhancements, see the [issues](https://github.com/m-lyon/hydra-lsp/issues) page.

## Installation

You can install `hydrust` through PyPI:

```bash
uv tool install hydrust   # or: pixi global install hydrust, pip install hydrust
uvx hydrust check conf/   # run once without installing
```

## Usage

`hydrust` provides the `check` subcommand for one-time CLI and CI invocations, as well as an LSP for hydra diagnostics over stdin/stdout:

```bash
hydrust check conf/   # diagnose configs on the command line
hydrust server        # LSP
```

### `hydrust check`

```bash
# Check a single file
hydrust check config.yaml

# Check several files, or a whole directory tree
hydrust check config.yaml overrides.yaml
hydrust check conf/

# Specify workspace root for local module resolution
hydrust check config.yaml -w /path/to/project

# Specify Python interpreter for site-packages resolution
hydrust check config.yaml -p /path/to/venv/bin/python

# Enable detailed resolution tracing for debugging
hydrust check config.yaml --trace-resolution

# Change verbosity level (error, warn, info, debug, trace)
hydrust check config.yaml -v debug

# Output in different formats (pretty, json, compact, github)
hydrust check config.yaml -f json
```

Directories are searched recursively for `.yaml` and `.yml` files. The walk honours `.gitignore` and `.ignore` files within the directory being walked, and skips hidden files and directories such as `.github/`. Symlinks are followed.

#### Options

| Option | Description |
| ------ | ----------- |
| `-w, --workspace <PATH>` | Working directory for resolving Python modules |
| `-p, --python <PATH>` | Path to Python interpreter for module resolution |
| `-v, --verbosity <LEVEL>` | Logging verbosity: error, warn, info, debug, trace |
| `-f, --output-format <FORMAT>` | Output format: pretty (default), json, compact, github |
| `--trace-resolution` | Show detailed resolution steps for each target (written to stderr) |
| `--error <RULE>` | Report a rule as an error; may be repeated or comma-separated |
| `--warn <RULE>` | Report a rule as a warning; may be repeated or comma-separated |
| `--info <RULE>` | Report a rule as information; may be repeated or comma-separated |
| `--hint <RULE>` | Report a rule as a hint; may be repeated or comma-separated |
| `--ignore <RULE>` | Turn a rule off; may be repeated or comma-separated. `--disable-rule` is an alias |
| `--default-convert <MODE>` | `_convert_` for nodes that set none: none (default), partial, all, object |
| `--default-recursive <BOOL>` | `_recursive_` for nodes that set none (default: true) |
| `-cp, --config-path <PATH>` | The directory or `pkg://` package of the primary config, as in Hydra |
| `-cn, --config-name <NAME>` | The primary config, as in Hydra |
| `-cd, --config-dir <DIR>` | An extra config search path directory, as in Hydra |
| `--main <MODULE:FUNCTION>` | Read the config path and name from the `@hydra.main` decorator of this function |

When `--workspace` is omitted, `hydrust` resolves Python modules against the current directory.

#### Contexts

Hydra builds one config from several files. A **context** is one Hydra launch: a primary config, a config search path, and overrides. `hydrust` cannot guess the context from a YAML file, so you state it. A file with a context gets the `unresolved-default` check: a defaults-list entry that selects an option that no root of the search path has. A file with no context keeps the single-file check.

There are three ways to state a context. Nothing scans the project: `hydrust` finds the contexts of one file when it checks that file.

**Flags on `hydrust check`**, with Hydra's names:

```bash
# Check the primary config of a launch
hydrust check -cp conf -cn config

# The same launch, for a file that an override selects
hydrust check -cp pkg://my_app.conf -cn config -cd configs +experiment=baseline configs/experiment/baseline.yaml

# Read the config path and name from @hydra.main
hydrust check --main my_app.cli:main
```

An argument that contains `=`, or starts with `+` or `~`, is an override. Every other argument is a path. A relative directory starts at the current directory. With no path, the primary config is checked. With a path and no `-cp` or `-cn`, the directory and name of the file are used. A path that is not on the search path of the launch is checked alone. The flags win over a `run` directive and the project file.

**A `run` directive** in the header comments of one file. The value is a Hydra launch with no program name:

```yaml
# hydrust: run[-cp ../../benchmark -cn ../full/benchmark/sbc]
# hydrust: run[predictor=baseline]
```

- Each `run` directive is one context. `run[]` is the launch of the file itself with no overrides.
- Without `-cp` and `-cn`, the directory and name of the file are used.
- A relative path starts at the directory of the file.
- A file with a `run` directive uses only those contexts. The project file is ignored for that file.
- The launch must reach the file: as its primary config, through an override, or through the defaults lists. If it does not, the directive is an error.

**A project file** at the workspace root: `hydrust.toml`, or the `[tool.hydrust]` table of `pyproject.toml`. If both exist, `hydrust.toml` wins.

```toml
# pyproject.toml. In hydrust.toml, write [[context]].

# The primary config is in a package. Experiment files are in the workspace, launched as
#   my-app -cd experiments/<name>/configs +experiment=<file>
[[tool.hydrust.context]]
main = "my_app.cli:main"
config-dir = "experiments/*/configs"
overrides = ["+experiment=*"]

# Many primary configs in one package
[[tool.hydrust.context]]
config-path = "pkg://my_app.conf.benchmark"
config-name = ["*", "../full/benchmark/*"]
overrides = [[], ["predictor=baseline"]]
```

| Key | Meaning |
| --- | ------- |
| `main` | `module:function`. The `@hydra.main` decorator of that function gives `config-path` and `config-name`. Its arguments must be string literals. |
| `config-path` | The directory or `pkg://` package of the primary config (`-cp`). |
| `config-name` | The primary config (`-cn`): one name or a list. A name can be a glob and can contain `..`. |
| `config-dir` | An extra search path directory (`-cd`). It can be a glob; each match is the search path of the files under it. `**` matches any number of directories, also none: `research/**/configs`. |
| `overrides` | The overrides of the launch. A list of lists gives one context per list. A comma list such as `db=mysql,postgres` gives one context per choice. |

Paths are relative to the project file. `*` and `?` do not cross a directory; a `**` component matches any number of directories, also none. A glob says which files a block applies to. It never starts a scan. A block makes a file **runnable** when the file is `<config-path>/<config-name>.yaml`, or when the file is `<search path root>/<group>/<option>.yaml` and an override such as `+experiment=*` matches it. If two blocks make a file runnable, the first block wins. A file in a declared config directory that no block makes runnable is a **fragment**, and a file outside every declared directory is unknown: both keep the single-file check.

`hydrust.toml` takes `[[context]]` at the top level. A `tool` table in it is an error.

The server reads the same project file and `run` directives. It watches the project file and the `.yaml` and `.yml` files of the workspace, and updates the diagnostics of the open documents when one changes on disk.

#### Continuous integration

`--output-format github` emits GitHub Actions workflow commands, so
diagnostics appear as inline annotations on the pull request. A complete
workflow, run with `uvx` so nothing needs installing beyond uv itself:

```yaml
name: Hydra configs

on: [push, pull_request]

jobs:
  hydrust:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - uses: astral-sh/setup-uv@v10.2.0
      - run: uvx hydrust@0.5.0 check --output-format github .
```

`_target_` resolution needs the Python packages your configs point at. If they
are not in the checked-out tree, install the project first and point `hydrust`
at that interpreter with `--python`:

```yaml
      - run: uv sync
      - run: uvx hydrust@0.5.0 check --output-format github --python .venv/bin/python conf/
```

#### Exit Codes

- `0`: No errors found
- `1`: One or more errors found
- `2`: Fatal error (path not found, invalid arguments, etc.)

Finding nothing to check is not an error: whether no YAML files matched at all
or none of the ones found are Hydra configs, `hydrust check` warns on stderr and
exits `0`.

## `hydrust server`

### Client Compatibility

A client can be pointed at any released server binary, and an old server quietly
ignores settings it was never taught to read. So the server describes itself in
`capabilities.experimental.hydrust` at `initialize` (`HydrustCapabilities::new`
in [src/backend/capabilities.rs](src/backend/capabilities.rs)):

- `protocolVersion` — the version of this block's shape.
- `supportedSettings` — keys read from `initializationOptions.settings`.
- `supportedRules` — codes accepted in `rules` and `disabledRules`.
- `features` — optional behaviours switched on *for this session*, after matching
  what the server can do against what the client asked for.

A client that sees the block uses it instead of any built-in table; servers
before v0.4.0 send no block, so clients fall back to a version table keyed on
`serverInfo.version` or `--version`. The reference client is the VS Code
extension ([hydra-lsp-vscode](https://github.com/m-lyon/hydra-lsp-vscode)), in
`src/common/compatTable.ts`.

## License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

## Acknowledgments

- Built with [tower-lsp](https://github.com/ebkalderon/tower-lsp) framework
- Python analysis design based on [ruff](https://github.com/astral-sh/ruff) and [ty](https://github.com/astral-sh/ty)

## References

- [Language Server Protocol Specification](https://microsoft.github.io/language-server-protocol/)
- [Hydra Documentation](https://hydra.cc/docs/intro/)
- [Tower-LSP Documentation](https://docs.rs/tower-lsp/)
