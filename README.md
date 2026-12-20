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
  - Missing defaults-list entries, when the [runtime context](#runtime-context) is provided
  - Launches that Hydra rejects, such as an override of a config group that is not in the defaults list, when the [runtime context](#runtime-context) is provided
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

When `--workspace` is omitted, `hydrust` resolves Python modules against the current directory.

#### Runtime context

Hydra constructs the parameters passed to a Python function from a primary config, a config search path, and overrides. We call this the **runtime context** of a Hydra launch. This runtime context can be made available to `hydrust`, so that it can check a config file as if it were run in that context, not just in isolation.

There are three ways to provide runtime contexts to `hydrust`:

- **`hydrust check call`**, with Hydra's command line arguments.
- **`run` directives** in the header comments of a `yaml` file.
- **A project file**: `hydrust.toml` or `[tool.hydrust]` in `pyproject.toml`.

**The three ways are independent.** `hydrust check call` is used in isolation, whilst the run directives and project files are collected when checking a file or directory. If multiple runtime contexts are provided, e.g. through providing both project files and run directives, `hydrust` checks the config in each context.

**`hydrust check call`**, with Hydra's command line arguments. It checks the primary config of one launch.

```bash
# Check the primary config of a launch
hydrust check call -cp conf -cn config

# The same launch, with an extra config directory and overrides
hydrust check call -cp pkg://my_app.conf -cn config -cd configs +experiment=baseline

# Read the config path and name from @hydra.main
hydrust check call --main my_app.cli:main
```

| Option | Description |
| ------ | ----------- |
| `-cp, --config-path <PATH>` | Overrides the `config_path` of `@hydra.main`: the directory or `pkg://` package of the primary config. A relative directory is resolved from the current directory |
| `-cn, --config-name <NAME>` | Overrides the `config_name` of `@hydra.main`: the primary config |
| `-cd, --config-dir <DIR>` | Adds an additional config directory to the config search path. A relative directory is resolved from the current directory |
| `--main <MODULE:FUNCTION>` | Read the config path and name from the `@hydra.main` decorator of this function. A decorator with no `config_path` gives the directory of the Python file below `version_base="1.2"`, and no directory from 1.2, as in Hydra |

**A `run` directive** in the header comments of a `yaml` file.

```yaml
# hydrust: run[-cp ../../benchmark -cn ../full/benchmark/sbc]
# hydrust: run[-cp ../../benchmark -cn ../full/benchmark/sbc predictor=baseline]
```

Multiple `run` directives can be specified, and each `run` directive corresponds to one runtime context.

**A project file**: `hydrust.toml`, or the `[tool.hydrust]` table of `pyproject.toml`, with `hydrust.toml` taking precedence if both are present.

`hydrust` looks for the project file in the workspace root, then in each parent directory. The workspace root is `--workspace`, else the current directory, for `hydrust check`, and the workspace folder in the editor.

```toml
# pyproject.toml. In hydrust.toml, write [[context]].

# Launched as `my-app -cd experiments/<name>/configs +experiment=<file>`
[[tool.hydrust.context]]
main = "my_app.cli:main"
config-dir = "experiments/*/configs"
overrides = ["+experiment=*"]

# You can provide multiple primary configs in one project.
[[tool.hydrust.context]]
config-path = "pkg://my_app.conf.benchmark"
config-name = ["*", "../full/benchmark/*"]
overrides = [[], ["predictor=baseline"]]
```

| Key | Meaning |
| --- | ------- |
| `main` | `module:function`. The `@hydra.main` decorator of that function gives `config-path` and `config-name`. Its arguments must be string literals. A decorator with no `config_path` gives the directory of the Python file below `version_base="1.2"`, and no directory from 1.2, as in Hydra. |
| `config-path` | Overrides the `config_path` of `main` (`-cp`): the directory or `pkg://` package of the primary config. A relative directory is resolved from the directory of the project file. |
| `config-name` | Overrides the `config_name` of `main` (`-cn`): the primary config. Can be one name or a list. A name can be a glob and can contain `..`. |
| `config-dir` | Adds an additional config directory to the config search path (`-cd`). A relative directory is resolved from the directory of the project file. It can be a glob; `**` matches any number of directories. |
| `overrides` | The overrides of the launch. A comma separated list, such as `db=mysql,postgres`, provides one runtime context per element. A wildcard option, such as `+experiment=*`, provides one runtime context per config file of the group. |
| `exclude` | Files and directories the block does not apply to. One glob or a list, resolved from the directory of the project file; `**` matches any number of directories. A glob that matches a directory excludes every file under it. |

Each block defines its own runtime contexts. A file that several blocks match is checked in the contexts of all of them.

**A wildcard option**, such as `overrides = ["+experiment=*"]`, means one launch for each config file of the group `experiment`. `*` matches any run of characters in the file name and `?` matches one, so `+experiment=nightly_*` selects some of the files.

- A file of the group, such as `experiment/baseline.yaml`, is checked in its own launch, `+experiment=baseline`.
- Every other file of the block, such as the primary config, is checked once for each file of the group. A diagnostic that several launches give is reported once, and it shows the override as the project file writes it.
- `hydrust` reads only the directory that the override names: `experiment/` in each directory of the config search path. It does not read the rest of the project. A file that is added to the directory or removed from it changes the launches.
- A problem that an entry of one experiment file causes is reported in that file, not in the primary config.
- Each runtime context of a block is limited to 128 launches. Two wildcard options multiply. Above the limit, `hydrust` skips every wildcard override of the context. When a pattern matches no file, or when no directory of the search path has the group, `hydrust` skips that override. It does not know the option and reports nothing for it.
- The wildcard is a pattern only in the project file. A `run` directive and `hydrust check call` state one launch, and `hydrust` reports nothing for a `*` there.

**What a runtime context checks.** `hydrust` builds the config of each launch as Hydra does: it reads the defaults lists in Hydra's order, places each config at its package, merges the configs, and applies the overrides. It then reports a launch that Hydra rejects, with the rule `invalid-launch` (an error by default):

| Hydra rejects | Example |
| ------------- | ------- |
| An override of a config group that no defaults list selects | `experiment=baseline`, when the launch needs `+experiment=baseline` |
| An `override` entry that names a group or a package that no defaults list selects | `override /db: postgres` in `experiment/nested.yaml` with no `# @package _global_` header |
| A config group that is selected twice | `+db=postgres`, when the defaults list has `db: mysql` |
| An override that selects a config that does not exist | `db=oracle`, when `db/oracle.yaml` is not on the config search path |
| The deletion of a config group that no defaults list selects | `~experiment` |
| A `group: ???` entry with no override that selects an option | |
| An `override` entry above another entry of its defaults list | |
| A `key=value` override of a key that is not in the config, a `+key=value` override of a key that is, or a `~key` override of a key that is not | `db.prot=3307` |

The diagnostic is on the defaults-list entry that causes the problem, when the entry is in the checked file. When an override causes it, the diagnostic is on the `run` directive that declares the launch. For a launch of the project file or of `hydrust check call`, it is on the first line of the file.

`hydrust` does not read the `hydra` config group, configs from `ConfigStore`, or a defaults-list entry with an interpolation. A launch that uses one of these gets no `invalid-launch` diagnostic that the part `hydrust` did not read could make wrong.

An override with a sweep function, such as `db=glob(*)` or `lr=range(1,5)`, gives one launch for each value. `hydrust` does not build these launches. It reports this once, with the rule `unsupported-override` (an information by default), and still checks the file on its own. A comma list, such as `db=mysql,postgres`, is supported: it gives one runtime context for each value.

Both rules can be turned off or set to another level, as any other rule: with `# hydrust: ignore[invalid-launch]` in the header or on the line of the entry, with `--ignore invalid-launch`, or with the `rules` setting.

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
