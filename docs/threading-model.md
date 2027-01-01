# Threading model

How hydra-lsp uses threads, and why it is set up this way.

Read this before changing any thread count, the concurrency level, or where a request handler does its work. Symbols are named rather than cited by line, so `rg` is the way to find them; the constants and functions this describes all live under `src/backend/` (pool sizing in `src/backend/pools.rs`) unless another file is given.

## The shape

Three layers, often confused with each other, plus the outbox. The layers are separate limits, and only the third is about threads.

```text
  stdin ──> tower-lsp decodes, builds a handler future per message
              │
              │  queued up to 100 deep (tower-lsp MESSAGE_QUEUE_SIZE)
              ▼
            buffer_unordered(8)          <- MAX_CONCURRENT_REQUESTS
              │   at most 8 handlers in flight, interleaved
              │   cooperatively on ONE thread
              │                            the outbox task shares this thread
              │                            ┌──────────────┐
              ├───────────────────────────>│ client outbox│──> stdout
              │   log messages,            └──────────────┘
              │   diagnostics, outgoing
              │   requests (never awaited)
              ▼
            handler awaits a pool job
              │
        ┌─────┴─────┐
        ▼           ▼
   latency pool  worker pool            <- rayon, 2 + 3 by default
   (2 threads)   (3 threads)               real OS threads, real parallelism
                                           fewer on a machine with < 6 CPUs
```

1. **One runtime thread.** `serve()` in `src/backend/server.rs` builds `tokio::runtime::Builder::new_current_thread()`.
2. **Eight concurrent handlers.** `MAX_CONCURRENT_REQUESTS` in `src/backend/pools.rs`, passed to `Server::concurrency_level`. Note the integration harness (`tests/common/mod.rs`) does *not* set this, so those tests run at tower-lsp's default of 4.
3. **Up to five pool threads.** 2 latency + 3 worker, from `pool_sizes` in `src/backend/pools.rs`, overridable through the `numThreads` setting and trimmed on a small machine — see *The default is capped by the CPU count* below.

Plus **one outbox task**, `src/backend/outbox.rs`. Not a thread and not a handler — it holds no lock and does no analysis, it only moves finished messages out to the client.

Total OS threads at rest: 1 runtime + up to 5 rayon + however many tokio's blocking pool spawns for `stdin`/`stdout` (typically 2). The outbox adds none — on a current-thread runtime a spawned task shares the thread that is already there. The runtime thread is the process's main thread, not a spawned one: `block_on` runs the server on the thread that called it.

`numThreads` is that whole count, runtime thread included, so the pools get `numThreads - 1`. See *`numThreads` counts the runtime thread* below.

Two kinds of short-lived threads are not in this count, because they mostly wait for the file system: `hydra-search`, which runs the Python search after `initialized`, and up to 16 threads that read the files of an installed package (`read_ahead` in `src/launch/installed.rs`).

## Why there is only one runtime thread

`tower_lsp::Server::serve` never calls `tokio::spawn`. The crate aims to be executor agnostic, so instead of spawning it builds three futures — read stdin, write stdout, and a `buffer_unordered` over in-flight handlers — and finishes with `join!(print_output, read_input, process_server_tasks)`. That is a single task. `Runtime::block_on` drives it on the calling thread.

`hydrust` spawns exactly one task of its own, the client outbox. Real work still goes to rayon and comes back through a `oneshot`; the outbox never runs any.

So extra tokio worker threads have nothing to run. `#[tokio::main]` (one worker per core) and `worker_threads(2)` were both tried, and both only added threads that sat idle. The outbox does not change that: it is parked on an empty channel almost all the time.

**The consequence that matters.** Handlers are concurrent but not parallel. Anything that blocks without awaiting — above all taking `Session::db`, a `parking_lot::Mutex` — stalls stdin, stdout, and all other in-flight requests until it returns. Tokio cannot steal past a blocked `parking_lot` lock, and here there is no other thread to steal to anyway. This is why work belongs on the pools.

The outbox shares that fate — it cannot run while the thread is blocked either, so messages queued during a long stretch under the lock go out in a burst afterwards. What it buys is that *sending* is not part of the stall: handing a message over is a channel push that returns immediately, where awaiting `Client` directly would add the client's read speed to the time the lock is held.

## Why the concurrency level is set explicitly

tower-lsp defaults `concurrency_level` to 4. Every handler that does real work hands one job at a time to one pool, so:

> in-flight pool jobs ≤ in-flight handlers

The one exception is the push refresh after a watched Python file, config file or project file changes, which hands one job per open document to the worker pool at once. It breaks the bound, but in the harmless direction: one handler can fill the worker pool.

At the default of 4, with 5 pool threads, part of the pool sizing is unreachable and `numThreads` above 5 (4 pool threads plus the runtime thread) does nothing at all: the queue that fills under load is tower-lsp's admission gate, not rayon's.

8 covers the 5 default pool threads plus a couple of notification handlers (`did_change`, `did_open`, `did_save`) alongside them. It is not a thread count; these are futures on the one runtime thread, so raising it costs memory for pending futures and nothing else.

For a push client, `did_open` and `did_change` hold their slot until their diagnostics are published, so they count against it like any request that waits on a pool — see *Known gaps*.

Note it limits handlers *started*, not messages *read*. tower-lsp builds each handler future as it decodes and queues it 100 deep, so stdin keeps draining well past 8.

## Where each request actually runs

| Handler | Where the work happens |
| --- | --- |
| `hover` | `composed_lookup` → snapshot → **latency pool** |
| `signature_help` | `composed_lookup` → snapshot → **latency pool** |
| `goto_definition` | `composed_lookup` → snapshot → **latency pool** |
| `completion` | `cursor_job` → snapshot → **latency pool** |
| `document_highlight` | `cursor_job` → snapshot → **latency pool** |
| `prepare_rename`, `rename` | `cursor_job_on` → snapshot → **worker pool** |
| `will_rename_files` | `run_job` → snapshot → **worker pool** |
| `references` | `cursor_job_on` for a config, `run_job` for a Python file → snapshot → **worker pool** |
| `code_action` | `run_document_job` → snapshot → **worker pool** |
| `composed_config` | `run_document_job` → snapshot → **worker pool** |
| `semantic_tokens_full` | snapshot → **latency pool** |
| `initialized` | **inline**: register the file watchers; then, if diagnostics are on, a snapshot → **its own thread** that searches the files of the workspace for launches (`start_python_search`, which runs `declared_contexts` for the `run` directives in the YAML files, and then `workspace_launches`, `workspace_store` and then `launch_store` for each entry point, through `search_python_files` in `src/launch/search.rs`). A cancelled search retries, and keeps the files that it has read. If it also searched installed packages, or a diagnostics job left out what they can change, it ends with a refresh of the open documents |
| `diagnostic` (pull) | snapshot → **worker pool**. A job for a config needs the result of the search of the workspace files. If that still runs, salsa blocks the job until it ends. See *Diagnostics do not wait for the installed packages* below |
| `did_open`, `did_change` | **inline**: input update; then push diagnostics, if the client uses push. For a config, then refresh its dependents (`refresh_dependents`) |
| `did_open`, `did_change`, `did_close` of a Python file or a project file | **inline**: keep the text of the file, so that a rename can see unsaved changes, and references give places in the text of the editor. The client sends these only if it can register for them, and rename or references are on |
| `did_close` | **inline**: soft-close the input and clear its diagnostics; for a config, then refresh its dependents (`refresh_dependents`) |
| `did_change_watched_files` | **inline**: `File::sync_path` for each changed Python file, config file and project file; then a refresh request, or push diagnostics for each open document |
| `refresh_dependents` | snapshot → **worker pool**: find the open documents that depend on the config, now or in their latest diagnostics, or tokens if diagnostics are off (`launch_files`); then push diagnostics for each, or one refresh request to a pull client that supports it. A cancelled search retries, unless a newer edit of the config replaced it |
| push diagnostics (`publish_diagnostics_for_document`) | snapshot → **worker pool**, in rounds — see below |

`cursor_job` (which `composed_lookup` calls) and semantic tokens are the latency-pool call sites. Pull `diagnostic`, push `publish_diagnostics_for_document`, `refresh_dependents`, rename, file renames, references, code actions and the composed config are the worker-pool call sites. Callers reach the push through `publish_diagnostics_if_needed`, which returns early for a pull client.

`HydraLspBackend::with_session` takes a *synchronous* closure — it runs inline on the caller's thread. It is not an escape hatch to a pool. `HydraLspBackend::snapshot` is what you want when work is going to a pool.

## Structural facts

**The db mutex is the real serializer.** `Session::db` is a single `parking_lot::Mutex`. Pools give you parallelism only for the stretch of a job that is not holding it. Adding threads does not help work that is queued on the lock.

**The pools isolate threads, not work.** Both pools reach `python::definition::resolved_definition`. When two requests want the same key, salsa blocks one until the other finishes, regardless of which pool they came from. Separating the pools stops a diagnostics burst from occupying every thread and leaving a hover waiting; it does not stop them contending on shared queries.

**Salsa cancellation is coarse.** A write bumps the revision and in-flight queries unwind with `salsa::Cancelled`. `spawn_on_pool` catches that and reports `PoolOutcome::Cancelled`; handlers turn it into `ContentModified` (or `ServerCancelled` with `retrigger_request` for pull diagnostics) so the client re-asks. `run_document_job` first runs the job once more if the document did not change, because the write was for something else. During fast typing the pools are therefore bursty — a lot of started-and-abandoned work.

**A dropped request cancels its own job.** On `$/cancelRequest` tower-lsp drops the handler future, and with it the `PoolJob` that `spawn_on_pool` returned. Dropping the job cancels the salsa `CancellationToken` of the snapshot the job queries through, so the job unwinds at its next cancellation check instead of holding a pool thread to the end. The job runs inside a single `attach`, because salsa clears the token each time the outermost attached scope exits, and a cancel that lands inside one top-level query call would otherwise be cleared before the next call checks. That reaches only the one snapshot, and needs no revision bump. It adds to revision cancellation rather than replacing it: a write still has to unwind every handle before it can take the database.

The token is disabled while a cycle-recovering query runs (`inherited_class_members` and `class_parent_attribute` in `python::mro`), so a job inside one stops once it leaves. A job blocked on a query another thread is computing waits for that thread to finish.

## Design decisions, and the alternatives rejected

### Fixed default instead of scaling with cores

The default is 2 + 3 however large the machine is. Scaling with cores is the obvious alternative and was how it started: the worker pool defaulted to `available_parallelism() - 2` and the `numThreads` clamp allowed up to `available_parallelism() * 8`, so a 16-core machine got 14 worker threads by default and could be asked for 128. Almost all of them never ran.

Neither pool's useful width grows with cores:

- **Latency = 2.** `semanticTokens/full` and `signatureHelp` fire together on an edit and are badly matched in cost — token extraction is cheap once the document is parsed and its targets are resolved, while signature help can sit in a cold `resolved_definition` reading and parsing Python. Two threads stop the cheap one queueing behind the expensive one. A third would need a third concurrent request, and in practice that means hover, which happens when the pointer rests rather than while typing.
- **Worker = 3.** The one real fan-out is re-validating every open document after a watched `.py` file, config file or the project file changes. That fan-out is already well below the open-document count, because documents sharing a `_target_` share one `resolved_definition` key. Three rather than two because this pool absorbs whole-workspace bursts while the latency pool only ever has one cursor position to answer for.

Reference point: ruff and ty cap their background pool at `min(available_parallelism, 4)` and run a single fmt thread (`ty_server/src/lib.rs`, `ty_server/src/server/schedule.rs`).

### `numThreads` counts the runtime thread

`numThreads` is every thread the server runs, not every thread it hands to the pools, so `pool_sizes` divides `numThreads - RUNTIME_THREADS`. The runtime thread is a real thread on a real core; someone setting `numThreads: 4` on a four-core box means "use this machine", and four pool threads *plus* the runtime thread would be one more than they asked for.

The consequences:

- The usable range is 0 (the sentinel) and `3..=11`. Below `MIN_NUM_THREADS` = 3 there is nothing left to divide once the runtime thread is taken out, and neither pool may be empty.
- `MAX_NUM_THREADS` = 11, one above the pool ceiling of 10, so the top of the range still reaches `MAX_POOL_THREADS`.
- The untrimmed default is `numThreads: 6`, not 5.
- The `initialize` log reports the total including the runtime thread, so it can be read straight against the setting.

`clamp_num_threads` holds the value in range and returns a warning when it had to move it, which `initialize` logs at `WARNING`. An out-of-range value is not a hard error: an older client that still offers 1 or 2 should get a working server and an explanation, not a refusal.

Client-side, `package.json` makes `hydrust.numThreads` an `enum` of exactly those values rather than `minimum`/`maximum`, because a range cannot express the hole at 1 and 2. The settings UI then rejects out-of-range values instead of letting the server clamp them, and `enumDescriptions` spells out the split each value produces.

### The default is capped by the CPU count

The *shape* of the default does not scale with cores, per the section above; its *size* is still bounded by them. `default_pool_total` gives `min(5, available_parallelism - 1)`, and `split_pool_total` divides that with the same rule an explicit `numThreads` gets, so the equivalence in the invariants section below still holds.

Two things this is not:

- **Not scaling with cores.** The default never grows past 5. This only stops it exceeding what the machine has.
- **Not a clamp on an explicit `numThreads`.** That is the next section, and it is still rejected. Nobody asked for the default number, so trimming it overrides no intent; trimming a number someone typed does.

The reserved CPU is for the runtime thread. It is idle almost all the time, but it is the thread that reads stdin, and if analysis occupies every core it is what gets preempted — the symptom being the editor waiting on a request the server has not read yet. The case that prompted this: a two-CPU CI box ran five analysis threads on two cores with the reader competing against all five.

Floors win over the cap. One CPU leaves a budget of zero, but `split_pool_total` still returns `(1, 1)`, because rayon reads `num_threads(0)` as "one per core". On a one-CPU machine the pools are oversubscribed by design.

Reduction is logged: `cpu_limited_default_note` appends the nominal default, the CPU count, and a pointer to `numThreads` — otherwise a quietly halved pool is indistinguishable from a slow server.

### `numThreads` is clamped to 11, not to the CPU count

`MAX_POOL_THREADS = MAX_CONCURRENT_REQUESTS + DEFAULT_LATENCY_THREADS` = 10, and `MAX_NUM_THREADS` is that plus the runtime thread. Filling `n` worker threads needs `n` concurrent diagnostic pulls, and only 8 handlers exist at a time, so beyond 10 pool threads no message mix can start them.

Clamping an explicit setting to `available_parallelism()` was considered and rejected:

- It reports what is available *now* — it honours cgroup quotas and CPU affinity. In a two-CPU container it would turn an explicit `numThreads: 6` into `(1, 1)`, on exactly the machine where someone was trying to tune, and leave them no way to say otherwise.
- The setting's whole purpose is to override what the server would pick, and what the server picks is already CPU-aware (previous section). A clamp that reimposes the same bound makes the override inert in exactly the case someone reaches for it.

The principle: a clamp should reject numbers that are *meaningless*, not numbers that are merely *suboptimal for the hardware*. Over-provisioning is reported instead — `oversubscription_note` appends a line to the `initialize` log when the total exceeds the CPU count.

### `numThreads: 0` means "server decides"

`clamp_num_threads` maps `0` to `None`, and `pool_sizes` matches `Some(0)` as well, so the sentinel is honoured by the sizing functions rather than by their one caller.

Worth stating explicitly because getting it wrong is silent and affects everybody. The VS Code extension sends `0` whenever the user has not set the option (`src/common/settings.ts` in [hydrust-vscode](https://github.com/m-lyon/hydrust-vscode)), and `package.json` documents `0` as "let the server decide". An earlier version clamped it to `1` instead, which hit the `0..=2 => (1, 1)` floor in `split_pool_total` — so **every default VS Code session ran a 1 + 1 split.**

### Cursor requests run as one job on the latency pool

Hover, signature help, go to definition and completion each run as one job: `cursor_job` in `src/backend/handlers/lookup.rs` takes a snapshot and hands the job the document input and the position. The job runs `parsed_yaml`, finds the object under the cursor, and resolves the Python, all on that one snapshot. Go to definition also tries its module and definition prefixes in the same job.

Only the feature toggle stays on the runtime thread. The job checks `is_hydra_file`: see *The diagnostics job decides whether a document is a Hydra file* below.

The handlers used to parse and find the object under `db.lock()` on the runtime thread, and only send the Python lookup to the pool. The parse is cached, but signature help and completion fire on the same keystroke as the edit, so they were often the first caller after it. Once a cursor request needs the composed config, finding the object reads and parses other files from disk, which must not block the runtime thread. One snapshot for the whole request also means the cursor position and the Python lookup always see the same text.

An edit of the document that cancels the job gives `ContentModified`, so the client asks again, as semantic tokens does.

Completion goes to the latency pool like the other cursor requests. It is on the typing path, and it resolves Python to complete targets and arguments. The latency pool stays at two threads: all four requests answer for one cursor position, and the reasoning under *Fixed default instead of scaling with cores* still holds.

Rename, file renames and references go to the worker pool. They compose a launch for each option of each group, which can take seconds in a large project.

Document highlight runs on each cursor move, so it goes to the latency pool. It reads only the open file. For a file with no runtime context of its own, it uses the launches of the other open documents, and it does not search the workspace.

References from a Python file search only the configs. The Python extension gives the places in the Python code.

For a name of the Python code, the job also searches the Python files of the workspace through `ty_ide::rename`, or `ty_ide::find_references` for a name of an installed package. The search of the text is parallel on the worker pool, because rayon uses the pool of the thread that starts it. The first rename finds the files on threads of their own (`HydraDatabase::index_python_files`), and the database keeps the list until a Python file is created or deleted.

### `semantic_tokens_full` uses snapshot + pool

It runs on a snapshot on the latency pool — not the worker pool, because highlighting is on the render path for each keystroke.

Running it inline under `s.db.lock()` is the obvious alternative and was how it started. The `semantic_tokens` query depends on `parsed_yaml`, so the first request after an edit pays a full YAML parse; holding the lock across that blocks the next `did_change` write, which is what every other handler waits behind.

The query also reads `target_shape` for each `_target_`, so a target that is not yet resolved makes the request read and parse Python, as signature help does. In practice the diagnostics pass has usually resolved the same targets first, so this cold case is rare. If measurements show token requests waiting on cold resolution, the next step is to return fallback tokens at once and send `workspace/semanticTokens/refresh` when resolution finishes.

The job also composes the launches that load the document (`DocumentCompositions` in `src/ide/composed_calls.rs`), as hover and signature help do. For a file with no runtime context of its own, these are all the launches that the workspace declares (`declared_contexts` in `src/ide/occurrences.rs`). The semantic tokens and the diagnostics use only those of the open documents, because an edit must find the open documents that it changes. The compositions are the salsa queries that the diagnostics job uses. Finding them needs the result of the search of the workspace files, so a request that arrives while the server still searches them waits for it, as a diagnostics job does.

A request superseded mid-flight returns `ContentModified` rather than `Ok(None)`, because `Ok(None)` would blank the client's highlighting until some later edit happened to produce a clean round.

### Push diagnostics run on the worker pool, in rounds

For a client without pull diagnostics, `did_open` and `did_change` publish the document's diagnostics themselves. `publish_diagnostics_for_document` computes them on a snapshot on the worker pool, as pull does, and the handler awaits the job before publishing.

They used to be computed inline, holding `db.lock()` across the whole run so no write could cancel them. That blocked every other request for as long as the run took, and once argument type checks were added, the first run for a target infers the types of its Python modules: about 0.6 s in a release build with torch installed and about 3.5 s in a debug build, with hover, completion and semantic tokens all waiting behind it.

Moving the run to a pool makes it cancellable, and unlike pull, push has no client-side retrigger to recover with. Two rules handle that:

- **Only the latest round publishes.** `push_rounds` on the backend holds, for each document, the number of the latest push round started for it. Each push starts a new round before its first `.await`, and a clear starts one too. A job publishes only if its round is still the latest when it finishes, so a result computed against an older revision never lands over a newer one, or over a clear. The check and the publish run together on the runtime thread, so no edit can come between them.
- **A cancelled round that is still the latest retries.** A write cancels every snapshot, not just those for the document it touched, so an edit to one document cancels the push for another. If the round is still the latest, nothing else will publish for that document, so it takes a fresh snapshot and runs again. If a newer round has started, it is dropped, because that round will publish.

A retry normally needs a write first, so it cannot spin. The exception is a panic in a query another thread was computing, which salsa reports to the waiting job as a cancellation. That retry computes the query itself and gets the panic, so it ends after a round or two.

### Diagnostics do not wait for the installed packages

The search of the installed packages for `ConfigStore` calls can take many seconds on a slow file system. While it runs, `PythonConfig::is_searching_packages` is true, and a query does not start that search. It records that its result can change (`can_change`), and the diagnostics job leaves out each diagnostic that a stored config could change. Hydra merges a config file onto a stored config with the same path, so these are:

- `unresolved-default`, and everything in a launch that needs a config that no file has.
- `missing-argument`, `missing-value` and `invalid-argument-type` in a composed config.
- `unresolved-interpolation` and `unsupported-resolver`.
- All argument rules for a call in a config that is not merged last.
- An error for an override whose key a stored config can add, and for a `run` directive that hydrust cannot confirm yet.

The end of the search sets the field to false, which cancels every running job, and refreshes the open documents. The field is false from the start for a pull client that does not support a refresh, and for `hydrust check`. A later change, such as a new import of a package that is not read yet, does not set the field again: the job then waits for the search.

### The diagnostics job decides whether a document is a Hydra file

A context can make a file a Hydra file when its text has no `_target_`, marker comment or `defaults` list. Finding the contexts of a file reads the project file and other files from disk, so it must not run on the runtime thread.

So the diagnostics job makes the decision. `document_diagnostics` in `src/ide/diagnostics/report.rs` returns an empty list for a document that is not a Hydra file and that no context makes runnable. `did_open` and `did_change` used to check `is_hydra_file` under the lock and clear the diagnostics of a document that failed it. They now start a push round for every document, and the empty list from the job is the clear. The cost is one worker-pool job for an edit to a YAML file that is not a Hydra file. With no project file, that job is two cached file lookups and the cached `is_hydra_file`.

When the project file or a config file changes on disk, the runtime thread only calls `File::sync_path` for it. Nothing is parsed there; the next job reads the file again.

The same job composes each context of the document (`compose` in `src/compose/composition.rs`). The composition is a salsa query, keyed by the context. It reads an open document through a salsa input, one path at a time; the runtime thread sets that input when it first creates a document. So an edit, or the opening or closing of a file that the launch does not read, leaves the cached result in place. Nothing of it runs on the runtime thread.

Hover, signature help, go to definition, completion and semantic tokens also decide in their job, because a fragment often has none of these marks. Completion does this on a copy of the document in which the half-written key or value is replaced, so that the document parses.

### Diagnostics jobs read open documents without a lock

An open document wins over its file on disk, so a diagnostics job must find the inputs of the other open documents. It must not wait for a lock that an edit can hold during its salsa write: that write waits for every snapshot to drop, and the job holds one, so the job and the edit would wait for each other.

So a job reads the documents with no lock. `documents` on the backend is an `RwLock<Arc<HashMap>>` that only the runtime thread uses. `diagnostics_job` clones the `Arc` on the runtime thread, and `open_set` in `src/backend/session.rs` reads it in the job. It builds an `OpenSet` (`src/config/source.rs`), which lists the open documents and is used to find contexts. A composition does not use this map: it reads open documents through the salsa input `EditorDocuments`. `get_or_create_document` changes the map only when it adds a document, because an input is never removed and never changes for its URI. An edit to a known document releases the lock before the salsa write. The cost on the runtime thread is one `Arc` clone for each job, and one copy of the map the first time a URI is opened while a job still holds the old one.

The lookup and the insert in `get_or_create_document` are separate steps. They are safe because the function runs only on the runtime thread and has no `.await`. With a multi-threaded runtime, two calls for one URI could create two inputs.

### Handlers never await the client

Every message out — `window/logMessage`, `publishDiagnostics`, `registerCapability`, `workspace/diagnostic/refresh` — goes onto the outbox queue (`src/backend/outbox.rs`) and is awaited by its drain task instead. There is deliberately no `Client` field on `HydraLspBackend`, so a handler cannot go around it.

This is not a tidiness rule, it is a liveness one. `tower_lsp::Server::serve` aborts the stream feeding stdout the moment stdin reaches end of file, and an aborted stream is never polled again. Its server-to-client queue holds one message, so the *second* notification a handler sends waits for space nobody will free; an outgoing request is worse, because no reply can arrive once the stdin reader has stopped. Either way the handler never finishes, `serve()` never returns, and the process stays alive doing nothing.

This happened in CI: an `initialize` that logged two messages hung `test_no_arguments_speaks_lsp_on_stdout` in about 1 run in 150. `tests/server_cli.rs` guards against it with `EXIT_TIMEOUT`, so a recurrence fails in 30 seconds instead of hanging the job.

The drain task can still get stuck this way, and that is the point: it holds no lock, nothing waits on it, and dropping the runtime drops it, so the process exits regardless.

Two consequences worth knowing:

- The queue is unbounded, so a slow client grows it rather than throttling handlers. `ty_server` makes the same trade. The alternative is letting the client's read speed set the pace of edits.
- Ordering is FIFO across *all* message kinds, which is what keeps a `clear_diagnostics` from overtaking the `publish_diagnostics` before it. Anything added to `ClientCall` inherits that; do not add a second queue.

`shutdown` waits for the queue to empty, bounded by `FLUSH_TIMEOUT`, so the tail of the log survives a clean exit without a hung client delaying it.

## Invariants

Enforced at compile time by the `const` block next to `MAX_POOL_THREADS`:

```text
DEFAULT_POOL_THREADS <= MAX_CONCURRENT_REQUESTS
DEFAULT_POOL_THREADS <= MAX_POOL_THREADS
MIN_NUM_THREADS <= DEFAULT_NUM_THREADS <= MAX_NUM_THREADS
```

The default split must be reachable (enough handler slots to start every pool thread) and expressible as a setting value (so `numThreads: 6` reproduces the untrimmed default). Expressibility survives the CPU cap because both branches of `pool_sizes` divide their total through `split_pool_total` — asserted for whatever this machine produces by `pool_sizes_default_matches_the_equivalent_explicit_total`.

Not enforced but true: raising `numThreads` requires raising `MAX_CONCURRENT_REQUESTS` to match, or the extra threads are unreachable. `MAX_POOL_THREADS` is derived from it so this mostly takes care of itself.

**If `MIN_NUM_THREADS` or `MAX_NUM_THREADS` changes, the client has to change with it:** the `enum` on `hydrust.numThreads` in `package.json`, its `enumDescriptions`, the setting description, and the evidence string in `src/common/compatTable.ts`, all in [hydrust-vscode](https://github.com/m-lyon/hydrust-vscode).

## Known gaps

Limitations left in place on purpose. Change one only with the reason it exists in hand.

**Ordering is safe, but only by accident of placement.** `buffer_unordered` polls futures for the first time in arrival order, and `did_change` calls `get_or_create_document` synchronously before its first `.await`. So the salsa input is updated before any later-arriving handler is first polled, and a hover arriving after an edit cannot be answered against the pre-edit revision. Completion order is unordered; the *input update* is not. If anything is ever inserted before that call, or an `.await` added ahead of it, that property is lost silently.

The outbox helps a little: logging is a plain call, so the only `.await` in `did_change` is the push diagnostics job, after the input update.

**Cold pushes can fill every handler slot.** For a push client, `did_open` and `did_change` hold their slot until their diagnostics are published. Enough cold pushes at once, such as many Hydra documents restored at startup, can fill all eight slots, and a hover then waits for one to finish. That is still far better than the runtime thread blocking; detaching the push from its handler would remove it.

**Push clients see some cross-file changes late.** The diagnostics of a document read other open documents, since an open buffer wins over its file on disk. A pull client re-pulls them on its own (`inter_file_dependencies`). For a push client, a change on disk pushes for every open document. Opening, closing or editing a config pushes for the open documents that show a runtime context which reads it. A runtime context can stop loading a document, so each diagnostics job stores the files that its result depends on (`launch_files` on the backend), and the search also uses them. With diagnostics off, the semantic tokens job stores them instead. The job stores them before it drops its snapshot: an edit waits for that, so the search after the edit sees them. A document with an invalid `run` directive is pushed each time, because the files that its error depends on are not known. A worker-pool job finds the documents.

## Where this lives in the code

In `hydra-lsp`:

- `src/backend/server.rs` — `serve()`: the `current_thread` runtime and `concurrency_level`.
- `src/backend/pools.rs` — the pool-sizing constants and the `const` invariant block; `pool_sizes`, `split_pool_total`, `default_pool_total`, `available_cpus`, `clamp_num_threads`, `oversubscription_note`, `cpu_limited_default_note`; `build_pools`, called only from `initialize`, which is the only place the pools are built; `spawn_on_pool` and `PoolOutcome`. Unit tests for all of the sizing logic are in the same file.
- `src/backend/session.rs` — `Session`, `snapshot`, `with_session`, `get_or_create_document`, `open_set`; the `documents` lock rule is documented on the field in `src/backend.rs`.
- `src/backend/handlers/` — the `LanguageServer` impl in `mod.rs`, one file per handler (`initialize` is in `lifecycle.rs`), and `cursor_job` and `composed_lookup` in `lookup.rs`.
- `src/backend/handlers/diagnostic.rs` — the pull handler, and the push path: `publish_diagnostics_for_document` and its rounds. The report building is in `src/ide/diagnostics/report.rs`.
- `src/backend/outbox.rs` — the outbound queue and its drain task.
- `tests/server_cli.rs` — `EXIT_TIMEOUT`, the guard against the outbox hang coming back.

In [hydrust-vscode](https://github.com/m-lyon/hydrust-vscode):

- `package.json` — `hydrust.numThreads`: the `enum` of settable values (`0`, `3..=11`) and its `enumDescriptions`.
- `src/common/settings.ts` — where the `0` sentinel is sent from.
- `src/common/compatTable.ts` — the compatibility evidence string for `numThreads`.
