# Changelog

All notable changes in mangle/rust will be documented in this file.

## Unreleased

### 🚀 Features

- **Deterministic `fn:time:now` under replication (leader-resolved
  evaluation time)**: programs whose rules call `fn:time:now` are now safe
  in a Raft cluster. Every command that triggers an IDB recompute
  (`Mutate`, `LoadProgram`) carries an `eval_time` (nanos since Unix epoch)
  stamped by the leader at propose time and replicated inside the command;
  each node's local recompute evaluates `now` at that instant instead of
  reading its own clock, so followers, log replays and snapshot restores
  (the snapshot records the last applied `eval_time`) all derive identical
  facts. The IDB cache key now includes the evaluation time. Commands
  applied without an `eval_time` (direct, non-replicated) keep the old
  local-clock semantics. Covered by interpreter, database, determinism
  (two-store replay + snapshot round-trip) and 3-node cluster tests.

- **Fixed per-process non-determinism in derived-fact order**: `Op::GroupBy`
  and temporal coalescing iterated their groups via `std::HashMap`, whose
  iteration order is randomized per process — so the same program could
  derive different facts on different nodes (empirically: the same
  `fn:collect` program produced a different list order in every process).
  The order surfaced through order-sensitive builtins (`fn:collect`,
  `fn:collect_distinct`, `fn:float:sum` via non-associative float
  addition). Groups now iterate in sorted key order (`BTreeMap`), making
  the collect order canonical, and snapshot serialization is sorted by
  program name (identical state → identical bytes). The in-process
  determinism tests cannot catch this class (both stores share one
  `RandomState`); regression tests assert the canonical order directly.

- **Multi-node Raft consensus for `mangle-server`, Phase 2 of the
  distributed plan**: a 3-node cluster with replicated, linearizable
  writes. New `mangle.RaftService` (internal, same port as the client
  API) carries Vote/AppendEntries/InstallSnapshot between nodes over the
  existing ConnectRPC stack; node addresses live in the Raft membership
  (no separate peer table). Cluster formation: static multi-node
  bootstrap (`config_schema.raft_bootstrap_node(Id, Addr)` on the
  bootstrapping node) or dynamic join via the new `Join` admin RPC
  (version-checked; mixed-version clusters rejected) with
  `config_schema.raft_join(Addr)`. Follower writes fail with
  `failed_precondition` and an explicit leader hint; `NodeStatus`
  reports id, leadership, term, applied/log indexes and membership;
  `RemoveNode` removes a node from the cluster. Leader failover,
  restart catch-up and join-time state transfer are covered by the new
  cluster tests (real TCP) and verified against real binaries.

- **Read consistency levels** (`ConsistencyLevel` on `QueryRequest`,
  Phase 3 of the distributed plan): `NONE` (default; any node answers
  from local state), `WEAK` (leader-only; followers reject with a leader
  hint), `STRONG` (the leader proposes a no-op through Raft and waits
  for it to apply — the result reflects everything committed before the
  read). Outside replicated mode all levels behave the same (local state
  is the only state). `NodeStatus` additionally reports per-program
  fingerprints (program source hash + external-EDB fingerprint, hex)
  so operators can compare nodes for external-EDB divergence.

- **Replicated (Raft) mode for `mangle-server`, Phase 1 of the distributed
  plan: single-node WAL durability** (opt-in). New crates `mangle-wal`
  (openraft log + vote store on redb, fsync per commit — the write-ahead
  log) and `mangle-raft` (openraft engine facade); `mangle-server` gains
  `FsmStore`, the Raft state machine over `ProgramStore`. Setting
  `config_schema.raft_dir(...)` enables it: writes append to the WAL and
  fsync before the RPC responds; snapshots (registry + fact ledgers,
  canonical protobuf form) bound the log and make restores fast;
  `config_schema.raft_bootstrap(1)` bootstraps a fresh cluster exactly
  once, importing `programs_dir` programs and migrating legacy
  `mutations.mg` logs into the Raft log as commands. Acknowledged writes
  survive restart via log replay (covered by tests and verified against
  the binary). `ReloadProgram`/`ReloadAll` return `failed_precondition` in
  replicated mode (they read local disk and would diverge the cluster).
  New config: `raft_dir`, `node_id`, `raft_bootstrap`.

- **Replicated command path for `mangle-server`** (first step of
  `DISTRIBUTED_PLAN.md` Phase 0 — the path to a rqlite-style replicated
  database): all writes now flow through a single serializable command
  type. New `mangle/command.proto` defines the `Command` envelope
  (`Mutate`, `LoadProgram`, `DeleteProgram`, `Noop`) with a Rust mirror and
  proto round-trip conversions in `mangle-proto`; `ProgramStore::apply`
  is the state machine's single write path. `InsertFacts`/`RetractFacts`
  client streams aggregate into one command per stream — one atomic
  all-or-nothing batch with a single IDB recompute — and streams spanning
  multiple programs are rejected. `MutationSummary.num_skipped` is now
  reported (duplicate inserts, retracts of absent facts, duplicates within
  a command), backed by a per-program replicated-fact ledger that will
  also drive snapshot serialization. Mutation streams are capped at
  2^20 ops per command. A two-store replay equivalence test
  (`tests/determinism.rs`) asserts that applying the same pseudo-random
  command sequence to two independent stores yields identical apply
  outcomes and identical canonical state — the precondition for Raft
  replication.

### ⚠️ Breaking Changes

- **Mutations of program-source-defined relations are now rejected** with
  `invalid_argument` instead of silently losing the write: relations
  defined by the program source (by facts *or* rules) are re-derived by
  every IDB recompute, so facts inserted into them vanished on the next
  mutation and retracted source facts resurrected. Runtime-mutable data
  must live in EDB relations — declared without facts in the source and
  seeded via the mutation API or EDB source files.

### 🐛 Bug Fixes

- **`ProgramStore::load` returned predicate lists in HashMap iteration
  order**, so two identical servers could answer `LoadProgram`/
  `ListPrograms` with differently-ordered predicates. Predicate lists are
  now sorted (found by the new determinism tests).

## [0.10.0] - 2026-10-24

### ⚠️ Breaking Changes

- **The deprecated JSON HTTP API of `mangle-server` has been removed**,
  as announced in the 0.9.0 release notes: the `/query`, `/eval`,
  `/programs`, `/programs/{name}` (GET/DELETE), `/programs/{name}/reload`,
  `/programs/{name}/insert`, `/programs/{name}/retract` and
  `/admin/reload-all` endpoints are gone. The Connect RPC API
  (`mangle.MangleService`, serving Connect, gRPC and gRPC-Web on one port)
  is the sole client API; the Connect JSON codec works with `curl` and
  standard tooling for simple needs. `AppState` moved from `handlers.rs`
  (deleted) to `store.rs` for library users. `serde`/`serde_json` are no
  longer dependencies of `mangle-server`.

### 🐛 Bug Fixes

- **A premise atom with a repeated variable matches only equal arguments**
  (mangle-go #98 parity): in `q(X) :- e(X, X)`, the second occurrence of
  `X` previously reused the same scan variable, so the later binding
  silently overwrote the earlier one and `e(1, 2)` matched `e(X, X)` with
  `X = 2` (aggregation premises like `e(X, X) |> do fn:group_by()` were
  affected too, corrupting group keys and counts). A repeated occurrence
  now scans into a fresh variable with an equality constraint, so only
  facts with equal arguments at those positions match.
- **Delay negations, inequalities and equalities until their variables are
  bound** (mangle-go PR #96 / #99 parity, plus its lazy unification of
  variable-variable equalities): premises were planned in source order,
  so `p(X) :- !e(X), q(X)` (or `X != 1` / `X = Y` before the premise that
  binds the variable) passed the binding analysis but failed at evaluation
  with "Variable not found" — and in the WASM path silently compared
  against an uninitialized value. The planner now reorders such premises
  to after the premise that binds their variables (mirroring mangle-go's
  `RewriteClause` delay), so premise order no longer matters for `!e(X)`,
  `X != 1` or `X = Y`. An equality is placed when it can be evaluated
  (all variables bound) or turned into a let-binding (one side a fresh
  variable, the other side bound); placing one equality can unblock
  another (or a waiting negation), so the waiting list drains to a
  fixpoint. Deliberate widening vs mangle-go, which requires an
  equality's apply-expression variables to be bound at the premise's
  position: `X = fn:plus(Y, 1), e(Y)` is accepted here (the delayed
  equality becomes a let-binding once `Y` is bound). The binding analysis
  resolves `var = expr` bindings with the same fixpoint, and still rejects
  equalities whose variables nothing binds. Negation/inequality variables
  that are not bound by the rule body (a transform `let` is too late)
  are compile errors instead of runtime failures.

- **Accept `fn:pair`/`fn:tuple` constructor values in fact positions**
  (mangle-go parity): `bar(fn:pair("a", 0)).` against a `.Pair</string,
  /number>` declaration (or `fn:tuple` against `.Tuple<...>`) now
  type-checks element-wise. `has_type` previously only understood list,
  map and struct constructor applications, so pair/tuple facts always
  failed their declared bounds. A `fn:pair` value also satisfies a
  2-element tuple type, matching mangle-go's tuple semantics.
- **Error when an atom cannot match any declared bound alternative**
  (mangle-go `feasibleAlternatives` parity): when a predicate has
  declarations but none are compatible with the argument types inferred
  so far — e.g. a variable bound to /number by one use reused in a /string
  column of a later self-join — the atom can never match and is now a
  compile error. Previously the checker silently fell back to binding
  from the first declared alternative, so `foo(X, Y) :- bar(X, Y),
  bar(X, Z), bar(Z, Y)` with `bar` declared `/string, /number` passed.
  Variable bindings from feasible alternatives now also error on
  provably-disjoint refinements instead of keeping the stale type.
  Temporal atoms are handled correctly: their 2 synthetic trailing time
  columns are trimmed before matching declared bounds and bind their
  variables to /time.
- **Report empty type meets as errors instead of silently dropping them**
  (mangle-go parity): a variable whose inferred type is provably
  incompatible with a later use — e.g. a /number variable unified with a
  string constant, a `:match_prefix` prefix disjoint from the variable's
  name type, a `:match_field`/`:match_entry`/`:list:member` argument
  incompatible with the struct/map/list element type, or a transform `let`
  refining a variable to a disjoint type — now fails the bounds check.
  Previously the empty intersection was discarded and the rule passed with
  its earlier (wrong) type. `:match_prefix` now meets against the raw
  prefix term (a `/foo` prefix means "names under /foo"), matching
  mangle-go.
- **Check filter predicate argument types and refine variables** (port of
  mangle-go's `BuiltinRelations`): `:lt`/`:le`/`:gt`/`:ge` require numeric
  arguments, `:time:*` /time, `:duration:*` /duration, and the
  `:string:*` predicates /string; unbound variables are refined to the
  predicate's argument type (so `foo(X) :- bar(X), :lt(X, 10)` infers
  X as /number). Widened where our runtime is deliberately more lenient
  than mangle-go: `:lt` also compares floats, and `:time:*`/`:duration:*`
  also accept plain numbers (compared as nanoseconds).
- **Check function arities and reject unknown functions** (port of
  mangle-go's `checkFunctions`/`checkExprArity`): every function
  application in rule premises and transforms is checked against an arity
  table covering all 67 functions the runtime implements — fixed-arity
  (`fn:list:get` takes 2, `fn:string:replace` takes 4, `fn:time:now` takes
  0, ...), var-arity folds and constructors, `fn:map`/`fn:struct` need an
  even number of arguments, reducers need at least one. Functions the
  runtime does not implement (`fn:ring_the_alarm`, mangle-go-only fns
  like `fn:mod`/`fn:list:cons`) are compile errors instead of runtime
  "Unknown function" failures.
- **Check function argument types** against the interpreter's runtime
  semantics, mirroring mangle-go's `typeOfFn` argument checks: `fn:plus` on
  a /string variable, `fn:sum` over strings in a transform, `fn:mult` on
  /name, `fn:sqrt`/float functions on non-numeric values, `fn:time:*`/
  `fn:duration:*` with wrong argument kinds, `fn:string:replace` argument
  positions — all now compile errors instead of runtime failures. Float
  functions accept /number (coerced); only provably-disjoint types are
  rejected, so unions like `.Union</number, /string>` never false-positive.
  The check runs for every rule, including rules whose head predicate has
  no `Decl`.
- **Fix `/number` etc. conforming to `/name`**: the name-hierarchy shortcut
  in `type_conforms` accepted any type starting with `/`, so all base types
  were (wrongly) subtypes of `/name`.
- **`fn:time:sub` result type** now depends on the second argument:
  (time, time) infers /duration, (time, duration) infers /time (previously
  always /duration).
- **Reject facts containing variables** (`q(X).`, `q(_)`, `q([1, X])`):
  facts are unit clauses with no body to bind variables; they must be
  ground. Previously these compiled and then failed at runtime
  (`Variable not found`) or matched nothing. Matches mangle-go's
  `CheckRule`, which requires head variables to be bound.

### 🚀 Features

- **Binding (safety) analysis for rules**, mirroring mangle-go's
  `Analyzer.CheckRule`. The bounds checker now rejects, at compile time,
  rules that previously failed at runtime (`Variable not found`) or —
  worse — silently produced wrong results:
  - variables in the head (or used anywhere) that are never bound by a
    positive atom, an equality, or a transform `let`;
  - filter built-ins (`:lt`, `:match_prefix`, string predicates, …)
    applied to variables not yet bound ("move the subgoal to the right");
  - `group_by` keys that are not bound variables, or not distinct;
  - head variables that are neither `group_by` keys nor aggregated when
    the rule has a `do fn:group_by` transform;
  - transforms that redefine body variables, or use variables that are
    not in scope (non-reducer `let`s see only group keys and earlier
    transform definitions);
  - `do`-transforms applying anything other than `fn:group_by` (the
    planner silently mis-planned these as group-bys).
- **Bounds inference for built-in functions** (`bound_of_apply_fn`):
  fixed misnamed function arms that never matched (`fn:float_plus` →
  `fn:float:plus` etc., `fn:struct_get` → `fn:struct:get`) and added the
  missing ones: `fn:pair`/`fn:pair:first`/`fn:pair:second`, `fn:map:get`,
  `fn:map:keys`/`fn:map:values`/`fn:struct:values`, `fn:float:minus`,
  the float aggregates (`fn:float:sum`/`max`/`min`), the `*:to_string`
  conversions, and all `fn:time:*`/`fn:duration:*` functions, following
  mangle-go's builtin function-type table. `fn:tuple` is documented as
  acting like identity (one argument), a pair (two) or nested pairs
  (more), matching mangle-go.

### 📖 Documentation

- Add `DISTRIBUTED_PLAN.md`: gap analysis and phased plan for turning
  `mangle-server` into a rqlite-style replicated database (Raft consensus
  via openraft, WAL on redb, command envelope, snapshots, consistency
  levels), modeled on rqlite's architecture.

## [0.9.2] - 2026-10-03

### 🐛 Bug Fixes

- Add missing `fn:collect_distinct` to planner.

## [0.9.1] - 2026-10-01

### 🚀 Features

- **Negated built-in predicates** (`!:list:member`, `!:match_field`,
  `!:lt`/`:le`/`:gt`/`:ge` incl. `:time:`/`:duration:` variants,
  `!:match_prefix`, `!:string:starts_with`/`ends_with`/`contains`):
  previously these fell through to the generic negation path, which looks
  the predicate up as a never-populated relation — the negation always
  succeeded, silently producing wrong results. The planner now emits a
  `Condition::Not` wrapping the built-in's check mode, requiring all
  variable arguments to be bound by earlier premises (negation cannot
  bind). Negation of built-ins without positive-form support (e.g.
  `!:match_entry`) is a compile error instead of a silent wrong answer.
- **WASM codegen reaches interpreter parity on the physical plan**: every
  `Op` and `Condition` variant now has emission.
  - Plain Datalog negation compiles to a host buffer protocol
    (`negation_begin` / `negation_push` / `negation_end`), mirroring the
    HashJoin pattern.
  - Built-in predicate checks (`:string:*`, `:match_prefix`,
    `:list:member`, `:match_field`) delegate to new host imports mirroring
    the interpreter's `eval_builtin_predicate`.
  - The binding forms of `:match_field` and `:list:member` compile to a
    `field_present` check + `compound_get` extraction and a
    `list_iter_start` iteration, reusing the scan protocol.
  - `Op::GroupBy` writes an aggregate description (key columns + function
    codes) to linear memory and iterates the host-computed groups via the
    existing `scan_aggregate_start` import; hosts implement all nine
    aggregate functions.
  - New interpreter-vs-WASM parity test suite in `mangle-driver` (24
    programs) asserting identical results in both execution modes.

### 🐛 Bug Fixes

- WASM codegen: `Op::GroupBy`, `fn:map:keys`/`fn:map:values`/
  `fn:struct:values`, and unknown functions previously compiled to
  silently wrong results (empty output, `compound_len`, or null); they now
  fail loudly at codegen time.
- `mangle-vm` test hosts: inserts are deduplicated value-based, matching
  the interpreter's set semantics for relations.
- `CsvHost::scan_aggregate_start` now fails loudly instead of silently
  returning no groups.

### 📖 Documentation

- README: new "Parity TODO" section documenting the remaining gaps towards
  mangle-go (missing `Expr::Call` function families in WASM codegen, the
  broken positive `:match_entry` form, absent built-in predicates and
  functions).

## [0.9.0] - 2026-09-22

### 🚀 Features

- **Connect RPC API for `mangle-server`** (design:
  `crates/mangle-server/RPC_DESIGN.md`): the new `mangle-proto` crate
  defines the canonical, schema-less protobuf encoding of Mangle facts
  (`Value`, row-encoded `Fact`, columnar `FactBatch` with typed packed
  columns) and the `MangleService` interface, generated with
  `connectrpc-build` on the buffa runtime (hermetic build via
  `protoc-bin-vendored`). The server serves it under
  `/mangle.MangleService/` for Connect, gRPC and gRPC-Web clients:
  server-streaming `Query`/`Eval` (row or columnar batches, `batch_size`/
  `limit` control), client-streaming `InsertFacts`/`RetractFacts`, and
  unary program management. The canonical encoding preserves Mangle type
  distinctions the JSON API loses (name vs string, time/duration as
  nanosecond integers, non-finite floats).
- `mangle-server` restructured into lib + bin with end-to-end integration
  tests covering both APIs.

### ⚠️ Deprecations

- **The JSON HTTP API of `mangle-server` (`/query`, `/programs`, `/eval`,
  `/admin/reload-all`) is deprecated.** It coexists with the Connect RPC
  API for one release and will be removed in the release after that.
  Responses carry `Deprecation: true` (RFC 8594) and a `Sunset` header;
  no flags or config changes are required to keep using it meanwhile.

## [0.8.0] - 2026-06-19

### 🚀 Features

- **New `mangle-parquet` crate**: `ParquetEdbSource` reads plain Parquet
  files (single file or a directory of `.parquet` files) as EDB facts,
  with **row-group predicate pushdown** via per-column min/max
  statistics. Supports the same `ColumnPredicate` pushdown protocol as
  `mangle-delta`; pushdown is best-effort and always re-checked in memory.
- **Shared Arrow → Mangle `Value` mapping**: the converter (`convert.rs`)
  moved from `mangle-delta` into `mangle-parquet::convert` (now `pub`),
  so Parquet and Delta Lake data are mapped to Mangle values identically.

### ⚠️ Breaking Changes

- **`mangle-delta` now uses the published `deltalake-core` 0.32** (was a
  path reference to a sibling `delta-rs` checkout). Same Arrow/Parquet 58.

### ⚙️ Miscellaneous Tasks

- `mangle-parquet` and `mangle-delta` are now full workspace members:
  inherit version/edition/metadata from `[workspace.package]`, use
  workspace dependencies, and resolve through the root `Cargo.lock`.
  Kept out of `default-members` so a plain `cargo build` stays light
  (DataFusion only pulled by explicit `-p`).
- Replaced `fxhash` with `rustc-hash`; general dependency updates.
- 12 `mangle-parquet` integration tests (row-group pruning for int and
  string columns, multi-file directory, all-pruned and `Neq` safety).

## [0.7.0] - 2026-04-15

### 🚀 Features

- **Persistent secondary indexes in `mangle-db`**: Every argument position of
  every relation is indexed transactionally. `Store::scan_index` /
  `scan_delta_index` now range-scan redb index tables instead of doing linear
  scans. Enables sub-linear point lookups on disk-backed datasets.
- **`Op::HashJoin` physical operator**: new two-way hash-join op for joins
  whose shared variable is unbound on both sides. Executed directly by the
  interpreter via an in-memory hash table keyed by the `join_keys`
  projection.
- **HashJoin planner fast path**: `Planner::with_hash_join(true)` (seeded
  from `MANGLE_HASHJOIN=1`) makes `plan_join_sequence` emit `Op::HashJoin`
  for eligible 2-premise joins. Off by default — falls through to the
  existing nested-Iterate + IndexLookup path.
- **HashJoin WASM codegen**: five new host imports (`hash_join_begin`,
  `hash_join_push`, `hash_join_commit_build`, `hash_join_probe`,
  `hash_join_end`) and corresponding `Backend` / `Host` trait methods.
  `Codegen::with_hash_join(true)` threads the flag through the internal
  planner. Match iteration reuses the existing `scan_next` + `get_col`
  imports.
- **Compressed SimpleColumn input**: `mangle-simplecolumn` now
  transparently decompresses gzip (`1F 8B`) and zstd (`28 B5 2F FD`)
  streams at read time via magic-byte sniffing. Gated behind optional
  crate features `gzip` (pulls `flate2`) and `zstd` (pulls `ruzstd`),
  both on by default. Pure-Rust implementations — no C toolchain
  required.

### ⚠️ Breaking Changes

- **`mangle-db` on-disk format**: tuples are now serialized with
  [postcard] instead of JSON, and the per-database `__format__` redb table
  carries a format version. Opening a database created by 0.6.0 fails with a
  clear error — **recreate the database** after upgrading. The switch
  shrinks on-disk size substantially (a compact variant-tagged encoding,
  no string field names) and fixes `Value::Compound` persistence, which
  previously serialized as `null`. `Value::Float` NaN bit patterns now
  round-trip exactly.
- **`mangle-common::Host` trait**: five new methods for the HashJoin
  protocol (`hash_join_begin`, `hash_join_push`, `hash_join_commit_build`,
  `hash_join_probe`, `hash_join_end`). Default impls `unimplemented!()`, so
  existing implementations compile unchanged; they only trip if a program
  compiled with HashJoin enabled is run against a Host that hasn't opted
  in.
- **Index-backed dedup in `DiskStore::insert`**: replaces the previous
  full-tier scan. Insert throughput on non-trivially-sized relations
  improves, but behavior on zero-arity relations now falls back to the
  scan path.

### ⚙️ Miscellaneous Tasks

- New `postcard` dependency in `mangle-db`.
- In-RAM `stable_indexes` / `delta_indexes` HashMaps removed from
  `DiskStore` — all index state lives in redb.
- 19 new mangle-db tests (8 index, 11 roundtrip / open-time validation),
  7 interpreter HashJoin tests, 2 planner emission tests, 1 end-to-end
  WASM round-trip test.

[postcard]: https://github.com/jamesmunns/postcard

## [0.6.0] - 2026-03-14

### ⚠️ Breaking Changes

- **`Value::Name` variant**: The `Value` enum now has a dedicated `Name(String)`
  variant for Mangle name constants (e.g. `/foo/bar`). Previously names were
  collapsed into `Value::String` at runtime. Any code matching on `Value` will
  need to handle the new variant. Built-in predicates (`:match_prefix`) and
  functions (`fn:time:trunc`, `fn:name:to_string`) now expect `Value::Name`
  instead of `Value::String` for name arguments.
- **Disk storage format**: `disk_store` serialization changed — names are now
  encoded as `{"__name__": "..."}` JSON objects. Existing databases created with
  0.5.0 will deserialize name values as `Value::String` instead of `Value::Name`.

## [0.5.0] - 2026-03-09

### 🚀 Features

- **Temporal facts**: Support for facts with validity intervals `@[start, end]`,
  implemented via synthetic columns approach matching the Go reference implementation.
  Includes interval coalescing after fixpoint convergence.
- **Float support**: IEEE 754 floating-point values across IR, interpreter, codegen, and server.
- **Comparison operators**: Support for `<`, `<=` in planner with cross-type numeric ordering
  (Duration/Number, Time/Number comparisons).
- **Built-in functions and predicates**: `fn:time:sub`, duration/time comparisons,
  and other built-in operations.
- **Time and duration types**: Full time/duration support with Go-compatible formatting
  (compound duration forms, RFC3339 timestamps, Howard Hinnant's civil date algorithm).
- **Negative number literals**: Parser and IR support for negative numeric constants.
- **mangle-wasm crate**: Browser-targeted interpreter compiled to WebAssembly.
- **Externref-based WASM value passing**: All Mangle values represented as `externref`
  in WASM with host-maintained value slab, string and compound type support.

### ⏱️ Performance

- Interpreter-in-WASM benchmark suite for three-way comparison
  (native, wasmtime, browser).

### 🐛 Bug Fixes

- Fix stratification to handle TemporalAtom variant in dependency graph.
- Fix cross-type Duration/Number and Time/Number comparison ordering.
- Fix coalescing to run after fixpoint convergence (not during semi-naive loop).
- Fix EDB/IDB classification for temporal atom predicates.

### ⚙️ Miscellaneous Tasks

- Bump wasmtime dependency to v41.
- Add configuration file support (`config.mg`) and durable EDB writes.
- Comprehensive test coverage for temporal facts (25 new tests across parser,
  interpreter, and driver).

## [0.4.0]

### 🚀 Features

- change of architecture, WASM execution
- seminaive evaluation, aggregation, indexed lookup

### 🐛 Bug Fixes

- add missing parser code

### ⚙️ Miscellaneous Tasks

- change AST, use interning (changes API)

## [0.1.1] - 2024-07-24

### 🚀 Features

- Add forgotten Display implementation for `mangle_ast::Term`

### 🐛 Bug Fixes

- Fix `repository` field in Cargo.toml (main reason for this release),
  pointed out in #34 (thanks!).

### ⚙️ Miscellaneous Tasks

- Add dependency on 'googletest' crate.

## [0.1.0] - 2024-06-11

- Initial set up.
