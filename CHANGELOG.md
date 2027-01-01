# Changelog

## [Unreleased]

- A `_target_` now resolves when its module imports it in `if TYPE_CHECKING:` and defines it in the `else` branch, or replaces itself through `sys.modules[__name__]`.
- A target with overloads and no implementation, such as targets in stubs, now gets the argument diagnostics. A problem is reported if no overload accepts the arguments.
- An unresolved `_target_` is now underlined only at the part that fails, and the message names that part.
- Hover on an argument of a `_target_`, or on an item of `_args_`, shows the parameter with its type, default, and description from a Google-style docstring. In a runtime context, this also works if the `_target_` is in another config, and the hover links to it.
- A dataclass `_target_` now takes its fields as arguments, in hover, signature help and diagnostics. For example, an unknown or missing argument of a dataclass is now an error.
- Completion now suggests `_target_` paths, argument names, argument values from `bool`, `Literal` and `None` annotations, and the groups and options of a defaults list, including those in `ConfigStore`.
- A base class or a field type that is named through an imported module, such as `nn.Module` after `from torch import nn`, now resolves. The inherited arguments and dataclass fields were unknown before.
- Hover on a key of a config shows the value that it replaces, and go to definition opens it. Hover also shows the file of an option in a defaults list, and what the names of Hydra do, such as `_self_` and `_partial_`.
- Go to definition on an argument of a `_target_` opens its Python parameter. It also opens the function of a `run` directive.
- Hover, go to definition, completion and signature help in a config with no runtime context of its own now use every launch of the workspace. Before, they used only those of the open files.
- Rename now works on the keys, groups and options of a config. It changes the keys, interpolations, defaults lists, packages, `run` directives and overrides of the project file that use the name, in every config of the launches that hydrust knows.
- Rename also works on the names that the Python code of the workspace defines: the classes, functions and methods in a `_target_`, their arguments, the fields of a dataclass config, and the names in `ConfigStore` and `compose` calls. It changes the code and every config that uses the name.
- If you rename or move a config, a Python module or a directory in the editor, the defaults lists, overrides, `_target_` paths, `run` directives and launches of the project file that use it now follow. `enableRename` turns this off.
- Find references now works on the keys, groups, options, targets and arguments of a config, and on the Python names that a config uses. From a Python file, it lists the places in the configs. A use that hydrust cannot confirm is not listed.
- The other places of the name at the cursor are now highlighted in a config.
- Added the `enableReferences` setting, which turns off find references and highlights.
- An editor can now show the composed config of a launch, with the source of each value. The request is `hydrust/composedConfig`.
- Added quick fixes. They change an unknown option or an unknown key of an interpolation to the closest name, and add a `run` directive to a config with no runtime context. `enableCodeActions` turns them off.
- Completion in a defaults list now suggests `.yml` configs.
- Completion now suggests the keys of the composed config, `# hydrust:` directives and their values, the package in a `# @package` header, and the resolvers of OmegaConf and Hydra in an interpolation.
- A `ConfigStore` config that is stored or imported in `if not TYPE_CHECKING:` is now found.
- If a file defines a class, a method or a function twice, hydrust now uses the last definition, as Python does.
- If the branches of an `if` or a `try` define or import one name differently, and hydrust cannot tell which branch runs, it no longer uses one of them. A `not-statically-known` information reports the `_target_`.
- **Breaking:** the rule `unclear-import` is now `not-statically-known`, which also covers a `_target_` or a `ConfigStore` schema with several definitions.
- If a file imports a name twice, hydrust now uses the last import, as Python does.

## [0.9.0]

- A config can now be checked in the context it runs in.
- Added `hydrust check call`, which checks a Hydra launch. It takes `-cp/--config-path`, `-cn/--config-name`, `-cd/--config-dir`, `--main`, `--compose` and Hydra overrides.
- `hydrust check` and the editor take contexts from the `run` directives of a file and from the project file.
- `hydrust check` and the editor also take contexts from the `@hydra.main`, `initialize*` and `compose` calls in the Python files of the workspace. A declared context wins over `@hydra.main`, but not over a `compose` call. A `# hydrust: ignore[...]` comment on the call turns off rules for its context. The server starts the search of the Python files when it starts, before a config is opened.
- The arguments of `@hydra.main` can now be module-level string constants, also for `--main` and the `main` key.
- Added the `unresolved-default` diagnostic, an error for a defaults-list entry that selects a config no root of the config search path has.
- A wildcard option in the `overrides` of the project file, such as `+experiment=*`, gives each config file of the group its own runtime context. `hydrust check` also checks the primary config, and any other file that the block launches, once for each match. The editor, and `hydrust check --no-expand`, check those files once, without the wildcard override.
- Added the `invalid-runtime-context` diagnostic, an error for a runtime context that Hydra rejects, also when a config it loads is not valid YAML.
- In a runtime context, the `_target_` and argument rules check the composed config, and report each problem in the file that causes it.
- Added the `incomplete-runtime-context` diagnostic, a hint that says why the composed config of a runtime context is not fully checked.
- Added the `unclear-import` diagnostic, an information for a `ConfigStore` config when `hydrust` does not know if the launching code imports the call that stores it, or which call runs last.
- A mapping that merges onto an interpolation, such as `${train}` or `${.x}`, now merges onto a copy of its target, as in Hydra. If `hydrust` cannot resolve the interpolation, only that value is not checked.
- In a runtime context, signature help and semantic tokens use the composed config, so they work on an argument whose `_target_` is in another config.
- In a runtime context, `hydrust` reads the configs that the launching code and its imports store in `ConfigStore`, also in installed packages, and checks values against their dataclasses. A change to a frozen dataclass is an error, as in Hydra. Go to definition on a defaults-list entry opens the dataclass, or the `store` call. While the server still searches the installed packages, it shows only the diagnostics that a stored config cannot change.
- Go to definition on a defaults-list entry opens the config file it selects, also with no runtime context. On `???`, it opens the option that the runtime context selects.
- Added the `unresolved-interpolation` diagnostic, an error for an interpolation such as `${db.port}` that names a key the composed config of a runtime context does not have.
- Added the `unsupported-resolver` diagnostic, a hint on a value from a resolver such as `${gpus:}`, when hydrust does not know the type that the resolver returns.
- An argument from a resolver with a known type is now type-checked. For example, `${oc.env:PORT}` is a `str`, so it is an error for an `int` argument.
- `missing-value` now also reports an argument whose interpolation leads to a `???`, in a runtime context.
- Go to definition, hover, completion and semantic tokens work on the keys of an interpolation. With no runtime context, they use the keys of the file itself.
- Added the `--no-config-store` option of `hydrust check` and the `enableConfigStore` setting of the server. They turn off the search for `ConfigStore` calls, for a project that does not use `ConfigStore`.
- `_convert_: object` now passes a structured config as an instance of its dataclass.
- Added the `no-runtime-context` diagnostic, a hint on the defaults list of a config that is checked with no runtime context.
- Added the `# hydrust: fragment` header directive, which marks a config that other configs source and that never runs alone. A missing argument or a `???` value in a fragment is reported only in a runtime context that loads it.
- Added the `conflicting-fragment` diagnostic, a warning on a `fragment` directive in a file that a `config-name` of the project file names without a wildcard.
- Added the `missing-default` diagnostic, a warning for an option that the defaults list leaves as `???` in a config that `@hydra.main` runs, when no runtime context is declared.
- Added the `unsupported-override` diagnostic, an information for an override with a sweep function such as `range()`, `choice()` or `glob()`. `hydrust` does not compose that runtime context.
- The server now watches the `.yaml` and `.yml` files of the workspace, and updates the diagnostics of open documents when a config changes on disk.
- Hover, signature help, go to definition and completion now run fully off the protocol thread.
- Added the `missing-value` diagnostic, a warning for a value of an instantiated object that is still `???`.
- A YAML file with a top-level `defaults` list now counts as a Hydra file, as one with a `_target_` key does.
- Fix: a file that holds only comments, such as a lone `# @hydra` line, no longer makes the YAML parser panic.
- Each rule's severity is now configurable: the `rules` setting maps a rule code to `error`, `warning`, `information`, `hint` or `off`, and takes precedence over `disabledRules` for the codes it names.
- `hydrust check` takes `--error`, `--warn`, `--info`, `--hint` and `--ignore` to set a rule's level.
- The "will be passed via **kwargs" hint now has the rule code `kwargs-argument`.
- Fix: a `_target_` with an interpolation, such as `_target_: ${x}`, no longer gives an "Invalid _target_ format" error.
- Fix: signature help now finds the right argument in an inline `_args_` list with a quote in it, such as `[don't, 1]` or `['C:\', 1]`, and in the second of two such lists on one line.
- Fix: semantic tokens for a `_target_` now take the symbol kind from the Python definition the target resolves to, instead of guessing it from the spelling.
- Added the `method` semantic token type to the legend.
- A `_target_` that names a class defined inside another class, such as `pkg.Outer.Inner`, now resolves.
- Fix: A `Class.attr` target where `attr = SomeClass` is assigned in the class body now resolves to `SomeClass`. Before, this worked only with a longer chain such as `Class.attr.method`.
- After a watched file changes, or an open config that another open config depends on, the server sends `workspace/semanticTokens/refresh` to a client that supports it, and advertises this as the `semanticTokensRefresh` feature.
- The `diagnosticRefresh` feature is no longer advertised when `enableDiagnostics` is off, because the server does not send that refresh then. In the same way, `semanticTokensRefresh` is absent when `enableSemanticTokens` is off.
- Fix: Hover, go-to-definition, signature help and completion now find the entry under the cursor in a flow mapping with several entries on one line, such as `{_target_: pkg.Model, lr: 1}`. Before, every lookup on that line answered for only one of its entries.
- Fix: A `# hydrust: ignore[...]` comment now applies to every `_target_` and parameter that starts on its line, not only to one of them.
- Fix: Methods decorated with the deprecated `abc.abstractclassmethod` and `abc.abstractstaticmethod` are now read as class and static methods.
- Fix: `staticmethod`, `classmethod`, `overload` and `type_check_only` are now recognised however they are bound, such as `import builtins as b`, `from typing import overload as ov`, `sm = staticmethod` or an import from a module that re-exports them.
- Fix: `_args_` can now be an interpolation, such as `_args_: ${a}`. Before, `hydrust` reported that it must be a list, and that arguments were missing.
- Fix: `_recursive_` and `_convert_` can now be interpolations. The arguments whose type depends on them are then not type-checked.
- Fix: `_partial_` can now be an interpolation, such as `_partial_: ${f}`. A missing argument is then not reported.
- Fix: `_partial_` and `_recursive_` now accept the YAML 1.1 booleans OmegaConf reads, such as `yes`, `no`, `on` and `off`.
- Fix: Definitions under `if sys.version_info` and `if sys.platform` branches now resolve, and imports under them are followed, according to the environment's Python version and the host platform.
- Fix: A method or nested class no longer stands in for a name that the module binds itself, such as through `from x import Name`. Before, `pkg.Name` could resolve to a method `Name` in some class of `pkg`.
- Fix: A config named with its `.yml` extension, such as `- model: resnet.yml`, `model=resnet.yml` or `config_name="config.yml"`, is no longer reported as missing when Hydra loads it.
- Fix: A YAML file with deep nesting, or with nested aliases that expand to a very large config, no longer stops the server or `hydrust check`. It gets a `yaml-syntax-error`.
- Fix: A `# hydrust: ignore[...]` comment no longer changes which overload hover, signature help and the checks use.
- Fix: `hydrust check` now applies `--ignore`, `--warn`, `--info` and `--hint` to `yaml-syntax-error`.
- Fix: The booleans `yes`, `no`, `on` and `off` now have the semantic token of a boolean.

## [0.8.0]

- Added the `invalid-argument-type` diagnostic.
- Fix: An instance-method `_target_` such as `pkg.Base.scaled` now needs `self` passed in the config, through `_args_` or a `self` key, as Hydra does.
- Fix: A `_target_` mapping inside a list parameter no longer gets a semantic token that overlaps its own, so its `_target_` value is coloured as it is outside a list.
- Fix: A `_target_` mapping inside `_args_` is now checked like any other nested target.
- Added the `# hydrust: convert[...]` and `# hydrust: recursive[...]` header directives, which sets the default `_convert_` and `_recursive_` for every node in the file.
- One `# hydrust:` comment can now hold several comma-separated directives, such as `# hydrust: convert[all], recursive[false], ignore[missing-argument]`.
- Added the `defaultConvert` and `defaultRecursive` settings, and the `--default-convert` and `--default-recursive` options of `hydrust check`.
- `hydrust check` and the server no longer log each of salsa's queries at the info level.
- Completion on `_partial_`, `_recursive_`, and `_convert_` now uses the parsed line lookup instead of falling back to scanning the document.
- Updated the ruff and ty crates to the revision behind ty 0.0.104, and salsa to 0.28.5.
- Python environment discovery now falls back to a `python3` or `python` on `PATH`, recognises Pixi environments, ignores an empty `VIRTUAL_ENV`, and skips a broken `.venv` instead of failing.
- Module resolution now uses ty's resolver. Resolution now follows Python's import order more closely, so some `_target_` values resolve differently:
  - A `builtins.py` in the workspace no longer shadows the builtins stub.
  - A site-packages module named like a stdlib module, such as `enum`, now resolves to the Python stdlib.
  - A regular package in a later search root now hides a namespace package portion of the same name in an earlier root, so `pkg.sub` in the workspace is unresolved when site-packages has a `pkg/__init__.py`.
  - A PEP 561 `<name>-stubs` package is now preferred over `<name>`.
- For a target typed by a stub (a typeshed stub, a `.pyi` beside its `.py`, or a `<name>-stubs` package), go-to-definition opens the implementation, and hover shows the implementation's docstring when the stub has none. For the stdlib the implementation is the interpreter's own source, except for modules compiled into the interpreter, such as `builtins`, which have none.
- Go-to-definition on a target with no source, such as `builtins.len`, opens a copy of its typeshed stub in a cache directory.
- A `Class.method` target now resolves when the class inherits the method, as `datetime.datetime.today` does from `date`. Go-to-definition also finds the method when the stub declares it on the class but the implementation inherits it.
- `os.path` targets such as `os.path.join` now resolve. A star import inside an `if sys.platform` branch is followed for the platform hydrust runs on.
- Python files are now parsed for the interpreter's Python version, read from `pyvenv.cfg` or the site-packages layout.
- Recognise `@builtins.staticmethod` and `@builtins.classmethod` when resolving Python method targets.
- Fixed a class attribute chain target (`pkg.Outer.mid.inner`) that failed to resolve when a later step passed through a file an earlier step had already imported through.
- A hover, signature help, go-to-definition, semantic tokens or diagnostics request the client cancels now stops its analysis, rather than running to the end and occupying a thread.
- Added go-to-definition on the segments of a `_target_`. On any segment before the last, it opens what the target names up to that segment: the module for `pkg` or `pkg.mod` in `pkg.mod.Class.method`, or the class for `pkg.mod.Class`. This works even when the full target does not resolve, as with a typo in its last segment. A module with a stub opens its implementation, and one with no source, such as `builtins`, opens the cached copy of its typeshed stub.

## [0.7.0]

- Removed unused dependencies and refactored internals.
- `hydrust check --trace-resolution` now shows the `*`/`**` prefix on variadic parameters.
- Parameter validation is split into one check per rule, over a single parameter-kind model.
- Diagnostics now carry `hydrust` as their `source`, in place of `hydra-lsp`. The pull-diagnostics identifier is renamed to match.
- `yaml-syntax-error` is now a diagnostic rule.

## [0.6.1]

- Overloaded targets are now narrowed to the overloads the node's keys and `_args_` match. Hover shows the matching overloads, signature help lists every overload with the first match active, and go-to-definition lands on each matching overload. Argument types are not compared.

## [0.6.0]

- Added support for Python builtins as a `_target_`, resolved from the typeshed stubs vendored by `ty_vendored`.
- Fixed issue where generic base classes didn't resolve, and where re-exported base classes didn't resolve.
- Added handling for `@overload` decorators: an overloaded symbol is now recorded as such and treated as accepting any arguments.
- Added support for `__new__` fallback when a class declares no `__init__`.
- Added `is_positional_only` to parameters, along with a new `positional-only-parameter` diagnostic. Hover now renders the `/` marker (`def len(obj: Sized, /) -> int`), and a positional-only parameter passed by name, or missing entirely, is reported with a message that points at `_args_`.
- A keyword key no longer satisfies a positional-only parameter when the callee also takes `**kwargs`: `f(a=1)` on `def f(a, /, **kw)` puts the value in `kw` and still raises "missing 1 required positional argument".
- Fixed parameter diagnostic ranges over-extending on a non-ASCII key.
- Diagnostics anchored to a parameter's line now point at that parameter's own column rather than the `_target_` key's.
- An inline `# hydrust: ignore[...]` on a parameter's own line now silences the diagnostics that point at it (`positional-only-parameter`, `unknown-argument`, `parameter-already-assigned`), not just a comment on the file header or the `_target_` line.
- Signature help now carries the same `/` and `*` markers as hover, and says when it is showing the first of several overloads.
- Hover now renders the bare `*` that opens a run of keyword-only parameters, alongside the `/` — `def sorted(iterable, /, *, key=None, reverse=False)`.
- An inline `_args_` flow sequence is now recognised from the value written after the colon rather than inferred from where its entries sit, so `_args_: # see [docs]` above a block sequence is no longer read as a flow sequence starting inside the comment.
- Fixed a panic when `_args_` contained a nested list or mapping (`_args_: [[1, 2, 3]]`).

## [0.5.1]

- Consolidate the release pipeline to compile each target once.
- The Windows zip now has a top-level `hydrust-x86_64-pc-windows-msvc/` directory, as the tarballs do.
- PyPI is published from the same workflow run as the GitHub Release.

## [0.5.0]

### Breaking

- **One binary.** The `hydra-lsp` and `hydra-check` binaries are gone. Everything is now `hydrust`, with two subcommands: `hydrust check` and `hydrust server`. An editor that used to launch `hydra-lsp` with no arguments must launch `hydrust server`; the VSCode extension does this from v0.1.7 onwards.
- **The crate is renamed `hydra-lsp` → `hydrust`**, so the release archives are now `hydrust-<target>.<ext>` and contain a `hydrust` executable. A VSCode extension older than v0.1.7 does not recognise the new asset name and silently stays on v0.4.2. `use hydra_lsp::` becomes `use hydrust::` for anything depending on the library.
- **Removed `server` cargo feature**, along with `--no-default-features`.
- `serverInfo.name` in the `initialize` response is now `"hydrust"`.
- **`hydrust check --disable-rule` rejects an unknown rule** as a usage error (exit 2) instead of warning and continuing.
- **`hydrust check` without `--workspace` resolves Python modules against the current directory**, even for a single file. `hydra-check` previously used the file's own directory.

### Other changes

- **Published to PyPI as `hydrust`.** e.g. `pip install hydrust`, `uv tool install hydrust`.
- `hydrust check` now accepts multiple files and directories. Directories are walked recursively for `.yaml` and `.yml` files, honouring `.gitignore`; discovered files that carry no Hydra markers are skipped silently.
- Added `--output-format github`, emitting GitHub Actions workflow commands so diagnostics render as inline annotations.
- Renamed `--format` to `--output-format`.
- JSON output is now a single document covering every checked file, rather than one document per file.
- The JSON `summary` now counts diagnostics only in `total`, reports `other`, and counts files that could not be read or parsed under a separate `failed_files` field.
- Reported paths always use `/` separators, so `--output-format github` annotations attach on Windows runners.
- Directory walks no longer apply the user's global git excludes (`core.excludesFile`), so a local run and a CI run check the same files.
- An unreadable directory or a file that disappears mid-walk is now logged and skipped, rather than aborting the whole run.
- Finding no YAML files to check now warns on stderr and exits 0, rather than being a fatal error (exit 2).
- The JSON `end_column` is now an inclusive 1-based column, matching `endColumn` in the github format; it was previously exclusive, so single-line values are one lower than before. A multi-line range that ends at the start of a line is reported as ending on the previous line, with `end_column` null (and `endColumn` omitted).
- The workspace root falls back to the canonicalized current directory, so it matches the paths reported for each file.

## [0.4.2]

- Fixed lazy package exports declared under `if TYPE_CHECKING:` (or `if typing.TYPE_CHECKING:`) not resolving when combined with a module-level `__getattr__` and `__all__` (fixes #43)

## [0.4.1]

- Fixed relative re-exports failing to resolve when a package sits under more than one search root, such as a virtual environment stored inside the workspace. The most specific containing root is now used to convert a relative import to an absolute module name.

## [0.4.0]

- Added an incremental cache built on salsa (`HydraDatabase`), so YAML parses, Python target resolutions, and diagnostics are reused between requests instead of being recomputed on every keystroke
- Cached YAML parsing per document version through the `DocumentInput`/`ParsedYaml` salsa inputs, replacing the previous `DocumentStore`
- Cached Python definition lookups in `python_cache`, keyed on the target string and the resolved search paths
- Routed Python source reads through `ruff_db::source_text` so resolved Python definitions participate in salsa's dependency graph
- Removed the `FileCache` wrapper from `PythonAnalyzer` and `ImportResolver` in favour of a single `read_source` helper backed by salsa
- Moved analysis off the async runtime onto two `rayon` pools (a latency pool for interactive requests, a worker pool for diagnostics), sized by the new `numThreads` initialization option
- Answered `textDocument/semanticTokens/full` from a database snapshot on the latency pool instead of inline under the database lock
- Sized the thread pools to a fixed 2 latency + 3 worker by default, rather than scaling the worker pool with the CPU count
- Fixed the server hanging instead of exiting when the client's pipe closes while a handler is talking to it
- Raised `tower-lsp`'s concurrency level from its default of 4 to 8
- Clamped `numThreads` to 11 rather than to the CPU count. Beyond that the threads are unreachable rather than merely oversubscribed.
- Registered `workspace/didChangeWatchedFiles` dynamically for `**/*.{py,pyi,pth}`, covering the workspace folders and — where the client supports relative patterns — each out-of-workspace site-packages root
- Replaced the `PythonConfig::cache_revision` global counter with per-file `ruff_db::files::File::sync_path` invalidation in `did_change_watched_files`, so editing one Python file no longer evicts every cached resolution
- Added per-directory `PthInventory` salsa input so `.pth` create/delete events invalidate editable-install resolution without flushing every cache entry
- Added pull diagnostics (`textDocument/diagnostic`), returning unchanged reports via result IDs when nothing has changed, and falling back to push publishing for clients without pull support
- Sent `workspace/diagnostic/refresh` after watched Python files change, so open configs pick up edits made outside the editor
- Cleared diagnostics when a document stops being a Hydra file or is closed, instead of leaving stale entries in the client
- Returned `ServerCancelled` with `retrigger_request` when a pull-diagnostic round is superseded by a newer edit
- Fixed server panics caused by salsa cancellation escaping into the rayon pools
- Fixed UTF-16 position handling for non-ASCII content, so positions match the encoding advertised to the client
- Fixed `.pth` parsing to follow Python's lexical rules, and to only cache `.pth` files on the search path
- Added `--version` and `--help` flags to the server binary, so a client can identify a binary before launching it; any other invocation still starts the stdio language server
- Added a self-describing `capabilities.experimental.hydrust` block to the `initialize` response, listing the protocol version, the settings keys and diagnostic rules this build understands, and the coarse features actually switched on for the session after negotiating against the client's capabilities

## [0.3.0]

- Added class name for `__init__` diagnostics
- Implemented `signature_help` for parameters
- Added support for `_args_`, `_convert_`, and `_recursive_`
- Renamed `invalid-target` diagnostic to `invalid-hydra-parameter` and included other checks within that rule

## [0.2.0]

- Refactored `yaml` parsing from `serde_yaml` to `saphyr`
- Added suppression comments
- Fixed issue where `missing-argument` diagnostic appeared for `cls` in class methods
- Fixed issue whereby non-conventionally named first arguments would not be filtered out in instance and class methods

## [0.1.5]

- Added support for `_partial_`
- Fixed issue of finding parent class docstring and signature when not overridden by child class
- Fixed module resolution for `classmethod`s and `staticmethod`s
- Refactored `PythonAnalyzer` to cache file reads
- Fixed parameter placement issue when parameter's were above `_target_`

## [0.1.4]

- Fixed issue with `goto_definition` filepath for re-exported modules
- Improved docstring rendering on hover

## [0.1.3]

- Fixed issue with `python` reimports not being found by `PythonAnalyzer`
- Created `hydra-check` CLI tool
- Removed dummy `CompletionResponse`s
- Fixed issue in `YamlParser` whereby parameters weren't being fully recursively searched
- Fixed issue with incorrect semantic token handling for sequences
- Fixed issue of `.pth` files not being used for python import resolution

## [0.1.2]

- Refactor of `YamlParser::find_valid_target_key` to simplify implementation

## [0.1.1]

- Fixes to `YamlParser` when encountering commented out `_target_` key or values

## [0.1.0]

- Initial release
