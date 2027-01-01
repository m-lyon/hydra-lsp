# Hydrust

A Language Server for [Hydra](https://hydra.cc/) configuration files, written in Rust.

## Features

### Currently Implemented

- ✅ **YAML Parsing**: Extracts `_target_` references and their parameters
- ✅ **Hover Support**: Shows rich information when hovering over `_target_` values, their arguments and interpolations:
  - Function signatures with parameter details
  - Class information and docstrings
  - The type, default and description of a `_target_` argument
  - Values of interpolations
  - The overwritten value of a key in a config
  - The file location of a defaults-list entry
- ✅ **Go to Definition**: Jump from `yaml`:
  - `_target_` to Python source file
  - a defaults-list entry to its config source
  - an interpolation to its definition
  - a `_target_` argument to its Python parameter
  - The definition of an overwritten key in a config
  - a `run` directive to its Python function
- ✅ **Diagnostics**: Parameter validation including:
  - Unknown parameters (unless `**kwargs` present)
  - Missing required parameters
  - Positional-only parameters passed by name instead of through `_args_`
  - Basic `_target_` format validation
  - OmegaConf missing values (`???`)
  - Unresolved interpolations, when [runtime context](#runtime-context) is provided
- Selecting a missing or invalid [Defaults List](https://hydra.cc/docs/tutorials/structured_config/defaults/) entry or override, when [runtime context](#runtime-context) is provided
- ✅ **Semantic Tokens**: Rich syntax highlighting for Hydra configurations:
  - Module path components (namespace tokens)
  - Class, function and method names
  - Parameter keys (parameter tokens)
  - Values (string, number, and property tokens)
  - Interpolations (variable and function tokens)
- ✅ **Completion**: Provides suggestions for:
  - `_target_` paths
  - Argument names and values
  - Defaults-list groups and options
  - The keys of the composed config
  - The keys and resolvers of an interpolation
  - `# hydrust:` directives, including the options and the Python code of a `run` directive
  - The `# @package` header
- ✅ **Rename**: Group renaming of variables that reference the same object:
  - Hydra `yaml` keys, including interpolations and the overrides that refer to them.
    - ***N.B.***: A key after a nested interpolation, such as `port` in `${servers.${env}.port}`, is not included in the rename.
  - Defaults-list entries, including the directory and filenames that they refer to.
  - The classes, functions and arguments of a `_target_`, and the names of a `ConfigStore` config, including the Python code where they are defined.
- ✅ **File Renames**: If you rename or move a config, a Python module or a directory in the editor, the defaults lists, overrides, `_target_` paths and config directories of the declared launches that use it follow. A config in a new group keeps its package: `db: mysql` becomes `store@db: mysql`.
  - ***N.B.***: If a defaults list cannot follow, nothing changes and a message says why.
  - ***N.B.***: A `config_path` or a `_target_` in Python code, a `hydra.searchpath` override, and the `exclude` globs of the project file do not follow.
- ✅ **Find References**: Lists every place that uses a name:
  - From a config: a key, a group, an option, or a `_target_` and its arguments, in the configs and the Python code.
  - From Python code: a class, function, method, argument or dataclass field, in the configs.
    - ***N.B.***: A use that `hydrust` cannot confirm is not listed, such as `cfg.db.port` where `cfg` has no type.
- ✅ **Document Highlight**: Marks the other places in the file that use the name at the cursor
- ✅ **Composed Config**: Shows the whole config of a launch, with the file or the override that supplies each value: `host: localhost  # conf/db/mysql.yaml`. It needs [runtime context](#runtime-context), and an editor with the command, such as VS Code.
- ✅ **Quick Fixes**: Changes an unknown option or interpolation key to the closest name, and adds a `run` directive to a config with no runtime context if the workspace has one `@hydra.main` function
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
| `--no-expand` | Check a file such as the primary config once, without the wildcard overrides of the project file, instead of once for each config that they match. |
| `--no-config-store` | Do not read the configs that Python code stores in `ConfigStore`. This makes the check faster for a project that does not use it, most of all on a slow file system. |
| `--default-convert <MODE>` | `_convert_` for nodes that set none: none (default), partial, all, object |
| `--default-recursive <BOOL>` | `_recursive_` for nodes that set none (default: true) |

When `--workspace` is omitted, `hydrust` resolves Python modules against the current directory.

#### Runtime context

Hydra constructs the parameters passed to a Python function from a primary config, a config search path, and overrides. We call this the **runtime context** of a Hydra launch. This runtime context can be made available to `hydrust`, so that it can check a config file as if it were run in that context, not just in isolation.

There are four ways to provide runtime contexts to `hydrust`:

- **`hydrust check call`**, with Hydra's command line arguments.
- **`run` directives** in the header comments of a `yaml` file.
- **A project file**: `hydrust.toml` or `[tool.hydrust]` in `pyproject.toml`.
- **Python code** that launches Hydra, with no declaration.

**The four ways are independent.** `hydrust check call` is used in isolation, whilst the run directives, project files and Python code are collected when checking a file or directory. If multiple runtime contexts are provided, e.g. through providing both project files and run directives, `hydrust` checks the config in each context. The exception is `@hydra.main` in Python code, which a run directive or project file replaces.

**`hydrust check call`**, with Hydra's command line arguments. It checks the primary config of one launch.

```bash
# Check the primary config of a launch
hydrust check call --main my_app.cli:main

# The same launch, with an extra config directory and overrides
hydrust check call --main my_app.cli:main -cd configs +experiment=baseline

# A launch with another config path and name
hydrust check call --main my_app.cli:main -cp pkg://my_app.conf -cn train
```

| Option | Description |
| ------ | ----------- |
| `-cp, --config-path <PATH>` | Overrides the `config_path` of `@hydra.main`: the directory or `pkg://` package of the primary config. A relative directory is resolved from the current directory |
| `-cn, --config-name <NAME>` | Overrides the `config_name` of `@hydra.main`: the primary config |
| `-cd, --config-dir <DIR>` | Adds an additional config directory to the config search path. A relative directory is resolved from the current directory |
| `--main <MODULE:FUNCTION>` | Read the config path and name from the `@hydra.main` decorator of this function. A decorator with no `config_path` gives the directory of the Python file below `version_base="1.2"`, and no directory from 1.2, as in Hydra |
| `--compose <MODULE[:FUNCTION]>` | Read the config path and name from the `compose` call in this function, or from the one outside a function |

Either `--main` or `--compose` is required.

**A `run` directive** in the header comments of a `yaml` file.

```yaml
# hydrust: run[--main my_app.cli:main -cp ../../benchmark -cn ../full/benchmark/sbc]
# hydrust: run[--main my_app.cli:main -cp ../../benchmark -cn ../full/benchmark/sbc predictor=baseline]
```

Multiple `run` directives can be specified, and each `run` directive corresponds to one runtime context. A relative `-cp` or `-cd` is resolved from the directory of the `yaml` file.

Hydra resolves a relative `hydra.searchpath` root, such as `file://extra`, from the current directory of the process. For a `run` directive, `hydrust` resolves it from the workspace root: `--workspace`, else the current directory, for `hydrust check`, and the workspace folder in the editor.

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
main = "my_app.cli:benchmark"
config-path = "pkg://my_app.conf.benchmark"
config-name = ["*", "../full/benchmark/*"]
overrides = [[], ["predictor=baseline"]]
```

| Key | Meaning |
| --- | ------- |
| `main` | `module:function`. The `@hydra.main` decorator of that function gives `config-path` and `config-name`. Its arguments must be string literals, or module-level constants that hold one. A decorator with no `config_path` gives the directory of the Python file below `version_base="1.2"`, and no directory from 1.2, as in Hydra. |
| `compose` | `module:function`, or `module` for a call outside a function. The `compose` call there gives `config-path` and `config-name`. |
| `config-path` | Overrides the `config_path` of `main` (`-cp`): the directory or `pkg://` package of the primary config. A relative directory is resolved from the directory of the project file. |
| `config-name` | Overrides the `config_name` of `main` (`-cn`): the primary config. Can be one name or a list. A name can be a glob and can contain `..`. |
| `config-dir` | Adds an additional config directory to the config search path (`-cd`). A relative directory is resolved from the directory of the project file. It can be a glob; `**` matches any number of directories. |
| `overrides` | The overrides of the launch. A comma separated list, such as `db=mysql,postgres`, provides one runtime context per element. A wildcard option, such as `+experiment=*`, gives each config file of the group its own runtime context. |
| `exclude` | Files and directories the block does not apply to. One glob or a list, resolved from the directory of the project file; `**` matches any number of directories. A glob that matches a directory excludes every file under it. |

Each block defines its own runtime contexts, and must have either `main` or `compose`. A file that several blocks match is checked in the contexts of all of them.

**Python code** that launches Hydra. `hydrust` finds the `@hydra.main`, `initialize`, `initialize_config_module`, `initialize_config_dir` and `compose` calls in the Python files of the workspace, so no declaration is needed.

```python
with initialize(config_path="conf", version_base=None):
    cfg = compose(config_name="config", overrides=["db=mysql"])
```

`hydrust` only reads arguments that are string literals, or module-level constants that hold string literals. `overrides` can also be a module-level list of strings. To silence a call that fails on purpose, put `# hydrust: ignore[invalid-runtime-context]` on the call.

In a runtime context, the `_target_`, argument and interpolation rules check the composed config. An `incomplete-runtime-context` hint names what `hydrust` could not check. Imports are followed through your own code and into the installed packages it imports, **but not from one installed package into another**. It does not read `hydra-zen` stores, or `store` calls on an object that a function returns (`get_store().store(...)`).

#### Fragments

A **fragment** is a config that other configs source and that never runs alone, so another file can supply its missing arguments and `???` values. Mark one in the header comments:

```yaml
# hydrust: fragment
```

Files in a config directory listed in `config-dir` are treated as fragments automatically if no `config-name` matches them.

The mark takes precedence over the project file: a marked file gets no runtime context of its own from it. If a `config-name` names the file without a wildcard, the two disagree, and the mark gets a `conflicting-fragment` warning. A file cannot have both a `run` and a `fragment` directive: the second one is an error.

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
