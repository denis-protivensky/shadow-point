# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

[Unreleased]: https://github.com/denis-protivensky/shadow-point/compare/v0.5.1...HEAD
[0.5.1]: https://github.com/denis-protivensky/shadow-point/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/denis-protivensky/shadow-point/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/denis-protivensky/shadow-point/compare/v0.3.3...v0.4.0
[0.3.3]: https://github.com/denis-protivensky/shadow-point/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/denis-protivensky/shadow-point/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/denis-protivensky/shadow-point/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/denis-protivensky/shadow-point/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/denis-protivensky/shadow-point/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/denis-protivensky/shadow-point/releases/tag/v0.1.0

## [0.5.1] - 2026-12-30

### Changed

- Lower the MSRV from Rust 1.65 to Rust 1.61. Macro-generated code now uses
  ordinary `match` expressions instead of `let ... else`, and the
  panic-hook test serialization no longer requires `Mutex::new` to be a
  const fn. There are no public API or runtime behavior changes. The
  repository lockfile keeps `tokio` at 1.21.2 for all-features tests on 1.61.

## [0.5.0] - 2026-12-02

Breaking release. `define_sp!` now generates a module, and each firing
thread installs its own guard. The removed APIs are listed below.

### Migrating to 0.5.0

**Update call sites.** Apply these syntax changes wherever you declare or
use hooks. For code that already used a private guard, expected fire counts
work as in 0.4.x.

| In 0.4.x | In 0.5.0 |
|---|---|
| `define_sp! { pub prefix Register { … } }` | `define_sp! { pub mod register_sp { … } }` |
| `RegisterSp::install_guard(v)` | `register_sp::guard(v)` |
| `invoke!(RegisterSp, before_store(v))` | `invoke!(register_sp, before_store(v))` |
| `RegisterSp::before_store` | `register_sp::before_store` |
| `s.before_store_when(pred, f)` | `s.when(pred).before_store(f)` |
| `guard.before_store(f).expect(n)` | `guard.before_store(f).fires(n)` |
| `guard.expect_calls(RegisterSp::before_store, n)` | `guard.fires(register_sp::before_store, n)` |

If you name the generated types explicitly, use `register_sp::Guard<T>`
and `register_sp::Hook`. Remove `SyncPoint` impls and bounds; `Hook` no
longer implements `Hash`, and `FireInfo` no longer implements
`PartialEq`/`Eq`. Rename any hook that now uses a reserved name
(`sequence`, `every`, `fires`, `verify`, `guard`, `with_dyn`, or `when`).
Hook arguments must be `Copy`. Use a shared reference to pass a non-`Copy`
value without moving it.

**From a shared guard.** Share the value with `Arc<T>` and install
`register_sp::guard(Arc::clone(&value))` inside each firing worker. Move
`every`, count assertions, `verify`, and sequence steps to the worker
that fires those hooks. Counts are now per guard. For cross-thread order,
wait on a `Gate` in the worker body, with a local `Duration` passed to
`must_wait` or `wait_timeout`. See [the two-writer example](examples/register_writers.rs).

**Check guard lifetimes and sequences.** Keep each `!Send` guard on its
installing thread and drop nested guards in reverse order. Assertions and
reclamation run when the last owner of the installation goes away. Every
sequence step is required. Replace `optional()` with `fires(hook, 0)` to
assert absence, or split tests that cover different branches.

### Changed
- `define_sp!` now generates a **module**: `define_sp! { pub mod name { … } }`.
  The 0.4.0 generated names (`XSp`, `XSpGuard`, `XSharedSp`, `XSharedGuard`,
  `XSeqBuilder`, `EveryClosures`, `SpExpect`, `XHook`, `XSyncPoint`) are gone.
  The user-facing surface is the `guard` constructor, the private
  `Guard<T>`, a hook-identifier constant per hook, and the `Hook` identifier
  type; the builders (`Seq`, `When`, `Every`, `Expect`) and the `with_dyn`
  dispatch seam are `#[doc(hidden)]` internals, and the `Hooks` dispatch trait
  is private to the generated submodule (not re-exported).
  Several sync points can now share a file (distinct module names); the
  one-invocation-per-module rule is gone.
- `install_guard` → `guard`. `Guard<T>` is the only guard type: it is
  private to the thread that installs it, keeps `Deref` and the full
  registration API (fire-once/`sequence`/`every`/`fires`/`verify`), and is
  `!Send` (`Rc` inside): moving one across threads is a compile error. A
  multithreaded test gives each firing worker its own `guard`; each guard's
  registrations and counts are that worker's own. For a production object
  shared by threads, guard an `Arc<T>` clone per worker.
- The private guard needs only `T: 'static`: the state and the dispatch
  closures never leave the installing thread, so fire-once/`sequence`
  closures and `when` predicates no longer require `Send`, and `every` no
  longer requires `Send + Sync`. `Rc`/`RefCell` state and captures are
  legal; a captured borrow still fails the `'static` bound.
- **One guard per firing thread; no central shared handle.** The 0.4.x
  shared mode (`install_shared`, `XSharedSp`) is removed: a central
  `sequence` parked a worker inside the instrumented function, holding its
  production locks — the lock the head's thread could need to arrive, a
  mutual deadlock until the park timeout. Multithreaded tests give each
  worker its own private guard; cross-thread order comes from `Gate` waits
  in the worker bodies after `invoke!`. Dispatch closures run on the
  worker's stack inside the instrumented function, holding its locks: they
  record traces and set gates. A deliberate freeze — a private dispatch
  wait with a local budget — is legitimate choreography only when the
  thread that releases it needs nothing the blocked frame holds; the budget
  bounds a mistake to a failing test rather than removing the deadlock
  class.
- `invoke!` takes the module path (`invoke!(name, hook(args))`) and expands to
  a block expression, so it works in expression position (closure body, block
  tail, `let` initializer) in both test and production builds.
- Hook identifiers are module constants (`name::before_store`) instead of
  associated constants on the entry point.
- Gated sequence steps: `s.<hook>_when(pred, f)` → `s.when(pred).<hook>(f)`.
  The predicate is stored untyped by `when`; each `.<hook>` adds the bound
  for that hook's arguments, so a single-hook predicate need only satisfy
  its own signature (a postfix `.when(pred)` on the builder cannot: it would
  have to fit every hook's signature at once).
- Both `fires` forms return the handle (`&Guard`), so fire-once
  registrations chain: `guard.a(f).fires(2).b(h).fires(1)`.
- Assertions and reclamation run in one place — `Owner<T>::drop` on the last
  `Rc<Owner<T>>` — without `unsafe` (`#![forbid(unsafe_code)]` stays).
  `State<T>` has no `Drop`; `Guard::drop` only restores TLS. `drop(guard)`
  while an inner guard is live gives no verdict and frees nothing; the last
  owner may be the inner `Guard`. The raise-or-print-on-unwind rule and the
  deliberate leak on a failing thread are unchanged.
- Counters are a `Vec<Cell<usize>>` sized by the hook list; the `__SP_COUNT`
  associated constant and the `[T; N]: Default` (N ≤ 32) ceiling are gone.
  The diagnostics name table lives on as a private `__SP_NAMES` in the
  generated machinery.
- The generated state of a private guard is single-threaded: `RefCell` for
  `every`/`sequence` and `Cell` elsewhere; poison recovery and `SeqCst` are
  gone. No user callback or destructor runs under a state borrow (the `when`
  predicate included). Observable change: calling `sequence` or `verify` on a
  guard from its own `when` predicate now panics with a `shadow-point:`
  diagnostic naming the guard's install site instead of self-deadlocking; the
  check is skipped while a panic hook unwinds, and a queue changed under the
  predicate by that hook is diagnosed before any step runs.
- Non-`Copy` hook arguments are rejected at the declaration (a nested-fn
  const check spans the declared type) instead of failing inside the
  expansion. Arguments must be `Copy`; declare a reference or raw pointer
  when the call site keeps the value.
- The reserved-hook-name list is rebuilt for the module surface (7 names,
  plain and raw): the fixed public names (`sequence`, `every`, `fires`,
  `verify`, `guard`, `with_dyn`, `when`) get the diagnostic as themselves
  and as `r#sequence`-style raw identifiers. `shared` is no longer reserved.
  All fixed machinery lives in a private submodule; fixed fields sit in
  `StateFixed` and the generated per-hook fields in `StateRegs`, both
  unnamed fields of `State`, so any other identifier (`value`, `state`,
  `new`, `hook`, `f`, `NAMES`, `__SP_NAMES`, `__sp_state`, `__sp_value`,
  `__sp_fixed`, …) is a legal hook name; the reserved names are rejected
  with a friendly `compile_error!` rather than a raw duplicate-definition
  error.
- `SP_TRACE` prints the zero-based call index, the same value
  `current_fire()` reports (0.4.0 printed `index + 1`).
- `Hook` no longer derives `Hash`, and `FireInfo` no longer derives
  `PartialEq`/`Eq`: the crate had no use for them, and the 0.5.0 breaking
  window is the time to narrow the public metadata surface.

### Removed
- Shared installations: 0.4.x `install_shared(value)` and
  `shared.install()` (`XSharedSp<T>`, `XSharedGuard<T>`).
- The shared-park dispatch arm, the sequence condvar,
  `park_timeout()`, `SP_PARK_TIMEOUT_MS`, and the timeout cache/resolver with
  their tests (`tests/park_timeout_env.rs`, the resolver unit tests, the
  32-bit `test32` CI job that existed for the cache boundary). The parking
  mechanism had no real consumer and was the only source of timeouts inside
  dispatch. A gate-wait budget is test policy: pass a local constant to
  `Gate::must_wait`/`wait_timeout`.
- `SeqBuilder::optional`, the `SeqEntry.optional` field, the shared-mode
  optional head-skip, and the `assert_fires` optional filter. Every sequence
  entry is mandatory; use `fires(hook, 0)` for "must not fire" or split the
  test.
- The deprecated `.expect(n)`, `.expect_calls(hook, n)`, and `PARK_TIMEOUT`.
  Use `.fires(n)` and `fires(hook, n)`; `PARK_TIMEOUT`'s replacement
  `park_timeout()` is itself removed with the parking (see above).
- The public `SyncPoint` marker trait (the dispatch trait stays internal for
  type erasure) and the `paste` dependency — the crate now has **zero
  non-optional dependencies**.

## [0.4.0] - 2026-11-10

### Added
- `fires` in both forms: `.fires(n)` on a fire-once registration and
  `fires(hook, n)` without a closure. Both pin the number of **hook fires**
  (not closure runs); they write the same expectation and the last call
  wins.
- `verify()` on both guard types: runs the same assertions as drop
  immediately, at the caller's location (`#[track_caller]`). Drop remains
  the fallback. A failed `verify()` unwinds before the guarded value's
  destructor, so that destructor deliberately does not run on that path.
  After a failure, Drop skips the remaining assertions: `verify()` owns the
  diagnostic, including mismatches it did not reach.
- `define_sp!` rejects hook names that collide with the generated surface
  (`sequence`, `every`, `expect_calls`, `fires`, `verify`, `install_guard`,
  `install_shared`, `install`, `with_dyn`, `optional`, the private state
  fields `value`, `calls`, `expected`, `shared`, `installed_at`,
  `sequence_cv`, and `__sp_reported`, the private `__sp_state`/`__sp_held`
  accessors, and the internal `__SP_NAMES`/`__SP_COUNT` constants) with a
  `compile_error!` naming the hook. A pair of hooks where one is
  `<other>_when` still collides pairwise; that restriction is documented but
  not checked by the list. Hooks named `fires`, `verify`, `__SP_NAMES`,
  `__SP_COUNT`, `__sp_state`, `__sp_held`, or `__sp_reported` are new
  rejections; rename them. The other reserved names already collided with
  0.3.x's generated surface.
- `park_timeout()`, the value the shared-mode sequence actually parks for:
  ten seconds unless `SP_PARK_TIMEOUT_MS` names milliseconds. The
  deprecated `PARK_TIMEOUT` keeps its meaning as the default value, so a
  consumer importing it is untouched until 0.5.0; the env is read once per
  process and cached in one atomic
  (no `unsafe`, no `OnceLock`, so MSRV 1.65 holds). The cache is `AtomicUsize`,
  not `AtomicU64`, so the function compiles on targets without 64-bit atomics
  (e.g. `armv5te`, the 32-bit floor consumers gate on). A value that does
  not parse, or is at or above `usize::MAX` milliseconds, falls back to the
  default **and says so on stderr** — a typo in a CI env should not
  silently change what a suite proves. `0` is legal: a
  choreography that can never advance then reports at once instead of
  parking. Resolution is unit-tested, and the park itself end-to-end in
  `tests/park_timeout_env.rs` (child processes with their own env, since the
  cache is per-process).
  Set the env for the ignored `unattainable_head_reports_the_park_timeout`
  to make that pass cheap; do **not** set it for a whole CI leg — parking is
  a mutual-deadlock guard, and a 200 ms budget can mistake a loaded
  scheduler for a stuck head and fail a correct test.
- Fault-injection recipe in the README FAQ ("Why not failpoints?") and
  rustdoc on `invoke!` and `define_sp!`: a test-only `inject: &Cell<bool>`
  flag argument, checked at the call site, `every` to gate it on the call's
  arguments, and a seam macro that carries the whole block. Names the
  boundary where `fail` still belongs: integration tests, staging,
  production, runtime arming — `invoke!` compiles only under `cfg(test)`.

### Changed
- **Breaking (semantics): a fire-once registration without a count now
  asserts exactly one hook fire.** A scenario that fired the hook zero times
  or more than once used to pass silently; it now fails at drop (or at
  `verify()`). `.fires(n)`/`fires(hook, n)` state a different count. An
  explicit count wins in either order: registration fills the default only
  when no count was set, under the same lock, so a concurrent explicit
  `fires` cannot be overwritten. Shared-mode counts are totals across the
  shared state, not one worker's. A second fire-once registration replaces
  the closure but does not reset the count.
  **Migration:** add `.fires(n)` where the hook fires more or fewer than
  once. The `.expect(n)` form still compiles and behaves the same.
- **Breaking (semantics): the sync-point state is reclaimed, not leaked.**
  `install_guard`/`install_shared` held it through `Box::leak`, so the
  guarded value's `Drop` never ran and everything a registration captured
  lived until the process did. Both now own it through `Arc`, and the last
  handle releases it — the guarded value's destructor becomes observable at
  guard drop (shared mode: at the last `Arc`), and an `every` closure's or an
  unconsumed fire-once's captures go with the state. No public signature
  changed and no `unsafe` appeared (`forbid(unsafe_code)` holds): the
  reference count replaced the `'static` proof — dispatch clones the handle
  before it calls out, which also keeps `EXEC_STACK`'s address identity
  from aliasing a freed state.
  On a thread that is already unwinding the state is **deliberately leaked**
  rather than freed: running a consumer's `Drop` there risks a double panic,
  the abort this crate's 0.3.2 work exists to prevent.
  Cost, measured (min of 11, two pinned cores, loaded machine): a fire
  through a live guard ~60 ns either way (≈+5 ns for the clone/drop),
  `install`+`drop` per cycle 290 ns → 95 ns, an uninstalled fire 1.7 →
  2.5 ns (test-only path).
  **Migration:** a test whose guarded value asserts inside its own `Drop`
  used to have that assertion silently skipped and now runs it, after the
  sync-point assertions. A downstream migration check found 0 of 54 tests
  changed verdict; that is the author's measurement, not reproducible from
  this repository. Treat a new failure there as a finding, not a regression
  in the harness.
  The `Weak` and flag shapes are reframed as choices about the destructor's
  *moment* rather than workarounds for a leak; the API list's "Leaks
  per-install state" entry, the `'static` bound's rationale and the generated
  `SpGuard`/`SharedSp`/`install` doc comments (which stated the value is
  never dropped) are updated to match.
- Rustdoc on `install_guard` and the README FAQ: the ownership section now
  describes reclamation instead of a leak — who holds a strong reference,
  the release order, the ownership table in rustdoc, and the `T::drop`
  migration note. `with_dyn` records why the handle is cloned before the
  call.
- Rustdoc on `install_shared` and the README: the parking section names
  `park_timeout()` instead of asserting that `PARK_TIMEOUT` is "not
  per-install configurable", and explains how to lower the budget — with the
  warning that it is a deadlock guard, so a short budget on a busy machine
  can fail a correct test.
- The README FAQ, the 0.4.0 notes, the reserved-name diagnostics, and the
  `#[deprecated]` messages: removals scheduled for 0.5.0 are stated in the
  future tense ("to be removed"), since they still compile and behave as in
  0.3.x. The failpoints entry now states the partial overlap and the
  `cfg(test)` boundary instead of claiming a different property, and the
  closing "find, inject, detect, or replace" summary line is dropped.
- The README gained a Disclaimer section before the license.

### Deprecated
- `.expect(n)` → `.fires(n)`, `expect_calls(hook, n)` → `fires(hook, n)`,
  `SeqBuilder::optional()` (use `fires(hook, 0)` or split the test; it can
  skip an entry in shared mode depending on which thread fires first), and
  `PARK_TIMEOUT` (use `park_timeout()`, which honors `SP_PARK_TIMEOUT_MS`).
  All four still compile and keep their 0.3.x behavior; they are to be
  removed in 0.5.0.
  `optional` was already weak in private mode and non-deterministic in shared
  mode; deprecating it in a patch would break `-D warnings` consumers, so it
  waits for the 0.4.0 minor.

## [0.3.3] - 2026-11-03

Documentation-only release; the public API is identical to 0.3.2.

### Added
- `examples/register_private.rs` — a private-guard register with a correct
  CAS-loop `increment` and a naive load/store counterexample; both are test
  targets.
- `examples/register_shared.rs` — a two-writer shared sync point with a
  `sequence` and a `Gate`; a test target.
- `README.md` is now the crate-level documentation
  (`#![doc = include_str!("../README.md")]`), so docs.rs renders the same
  quick start, modes, cheat sheet, examples, FAQ, and compatibility notes.

### Changed
- The README was rewritten for 0.3.x: quick start, the two install modes,
  registration cheat sheet, runnable examples, FAQ, compatibility, and
  debugging.
- The operational API reference moved from `docs/guide.md`,
  `docs/shared-mode.md`, and `docs/integration.md` into rustdoc on
  `define_sp!`, `install_guard`, `install_shared`, `invoke!`, `Gate`, and
  the generated builders.
- The alternatives discussion was folded into the README FAQ (failpoints;
  loom/shuttle; Miri/TSan and simulators).

### Removed
- `docs/` — its content now lives in rustdoc, and the README is the single
  prose entry point. No runtime or API behavior changed.

## [0.3.2] - 2026-10-30

### Added
- The generated public items carry doc comments, so a consumer that keeps
  `#![deny(missing_docs)]` builds the **test build of its library crate**
  with hooks installed (`missing_docs` is inert in integration-test crates,
  so `tests/` files never saw the lint).
  Before, every generated trait, method, struct, enum variant, builder and
  associated constant tripped the lint (production builds were clean because
  the caller gates `define_sp!` with `#[cfg(test)]`), which forced consumers
  into an `#[allow(missing_docs)]` wrapper module. Pinned by the crate's own
  `deny(missing_docs)` plus a `#[cfg(test)] pub mod sp_docs` probe: the lint
  is inert outside a library crate and for `#[doc(hidden)]` items, so only
  this shape catches a generated item losing its doc comment.
- `tests/cross_thread.rs`: `unattainable_head_reports_the_park_timeout`
  (`#[ignore]` — it parks for the full `PARK_TIMEOUT` by design) pins that
  the shared park arm fails with the timeout diagnostic instead of hanging.
- `tests/single_thread.rs`: `second_sequence_replaces_the_first` pins that a
  second `sequence` call swaps the whole deque rather than appending.

### Changed
- Drop-time assertions (`sequence` not fully consumed, `expect_calls`
  mismatch) are **printed instead of raised when the thread is already
  unwinding**. A panic from a `Drop` during unwinding is a double panic, and
  a double panic aborts the test binary: the harness stops reporting, tests
  that had not started are lost, and the test's own failure — the real one —
  is buried under the abort. An incomplete scenario is a symptom of that
  failure, not a second one. The assertion is raised exactly as before on a
  thread that is not unwinding. The printed line carries
  `(while unwinding)`, and it is written with `let _ = writeln!(stderr(), ..)`
  rather than `eprintln!`: a failed write makes `eprintln!` panic, and on this
  path a second panic is exactly the abort the change removes. Writing to
  `stderr()` directly also bypasses the harness's output capture, so the line
  reaches the terminal even on a passing `#[should_panic]` test, where
  `eprintln!` would be captured and discarded. The **raised** path keeps
  its payload byte-for-byte:
  the sequence assertion was `assert!(cond, msg)` (bare message, so `panic!`
  reproduces it) and the count assertion was `assert_eq!(a, b, msg)` and is
  raised that way again — the wrapper line and the left/right echo are part
  of what consumers match (verified against `v0.3.1` on stable and 1.65;
  `raised_assertions_keep_their_payload_shape` pins it). The generated
  `install_shared` doc, the `SpGuard` doc and the README mode table, which
  all promised an unconditional drop-time panic, now state the conditional
  form — in both table cells, not just the private one (`install_shared`'s
  Caveats and `SharedSp`'s drop doc among them); `docs/shared-mode.md` gains
  the same rule at the last-`Arc` drop step of the install checklist.
- The unwind trade now has a named cost: `thread::panicking()` is true in a
  `#[should_panic]` test as well, so such a test **passes** with an
  incomplete scenario where the old code aborted the binary. Documented in
  the guide's "Keep a failure one test" (four habits), pinned by
  `should_panic_test_passes_with_an_incomplete_scenario`. The two shapes
  that keep the teeth are named beside it: end the scenario and
  `drop(guard)` before the expected `panic!` (pinned by
  `guard_dropped_before_the_expected_panic_still_asserts`), or keep the
  guard outside a `catch_unwind`.
- `docs/guide.md`: "The leak and what it owns" — the four leak cases, each
  derived from who holds what (`Arc` in `T` never drops, `Weak` in `T` drops
  when the test decides, a consumed fire-once closure drops, an `every`
  closure never does) and the three test shapes that work with them. The
  shapes name the pitfalls they avoid: hook closures are `'static`, so the
  `Weak`-guarded shape carries its own `Weak` clone, never the `Arc`; the
  flag shape names which object implements `Drop` and who owns it; and the
  third tests the destructor outside the sync point entirely — ordinary
  `Drop`, no hook. The guard API list points at the section, and its
  drop-assertion bullet matches the new unwinding rule.
- Generated doc comments no longer link `[`Gate`](crate::Gate)` — v0.3.1's
  one generated `crate::` link: inside a consumer crate `crate::` resolves
  against *that* crate's root, so rustdoc renders a dead
  `href="crate::Gate"` (verified in a consumer's rendered HTML;
  `-D warnings` does not catch it).
- `docs/guide.md`: "Keep a failure one test" — the four test-writing habits
  that make one bad scenario cost one test (guard in a narrow scope with
  assertions after it, `expect(n)` when the claim is only a count, finish
  the scenario before a `#[should_panic]`, collect through the closure
  instead of asserting inside it); the panic-behavior paragraph and the
  debugging reference updated for the new shape, the double-panic rationale
  now in one place with a link from the other. The narrow-scope example
  counts with `expect_calls` and collects with `every` — a fire-once
  registration runs its closure on the FIRST fire only, so three fires
  collect one key while `.expect(3)` still passes (the counter counts
  fires, not closure runs) — and reads the collected Vec under the lock
  instead of `Arc::try_unwrap`, which the leaked registration's own `Arc`
  clone defeats with an opaque `Err(Arc)`.

### Internal
- The `# Example` block in the `define_sp!` docs was fenced
  ```` ```ignore ````, which still **collects** it as a doctest — and that
  test does not compile (`define_sp!` unqualified in a doctest scope). It was
  invisible because the default suite skips ignored items; it turned red the
  moment the suite gained a test that is ignored by design, since
  `cargo test -- --ignored` runs every ignored item in the crate. Now fenced
  ```` ```text ````, like the sibling `# Specification syntax` block in the
  same doc. This is what makes an `-- --ignored` pass possible at all:
  before it, such a run could not be green for any reason.

## [0.3.1] - 2026-09-26

### Changed
- README: crate badges (crates.io, docs.rs, MSRV, license, CI); Quick start
  now precedes the install-modes taxonomy; the three-patterns table merged
  Mode+Threads and dropped the Count checks column (covered by the modes
  table and the guide) — tables render poorly on crates.io.

### Internal
- Repository now publishes CI (GitHub Actions: test on stable + 1.65 MSRV,
  fmt, clippy, docs) and a committed `Cargo.lock` pinning tokio 1.21.2 for
  the MSRV leg.

## [0.3.0] - 2026-09-26

### Added
- `TokioAsyncGate` behind the `tokio-async` feature: non-parking async
  milestone counter for tests on a tokio `current_thread` runtime. `fire()`
  from hook closures, `wait_at_least(n)` from the async test body
  ([#12](https://github.com/denis-protivensky/shadow-point/pull/12)).
- `current_fire()` / `FireInfo`: metadata about the hook fire currently being
  dispatched on this thread (hook name, call index) ([#12](https://github.com/denis-protivensky/shadow-point/pull/12)).

### Changed
- Deduplicated `define_sp!` generated code (−76 net lines): sequence/every/
  fire-once registration bodies moved into `__Sp` helpers; guard and `SharedSp`
  delegate in one line each; single `assert_fires` used by both `Drop` impls
  ([#21](https://github.com/denis-protivensky/shadow-point/pull/21)).
- Per-hook call counters are fixed-size arrays indexed by hook discriminant
  instead of a shared map — lock-free on the fire path
  ([#23](https://github.com/denis-protivensky/shadow-point/pull/23)).
- `tokio` dependency trimmed to `sync` only (no `rt`/`macros`), keeping the
  proc-macro chain out of the build graph
  ([#23](https://github.com/denis-protivensky/shadow-point/pull/23)).
- Derived `Default` replaces hand-written constructors where possible
  ([#23](https://github.com/denis-protivensky/shadow-point/pull/23)).
- `Gate` panic-safety: poisoned locks recovered via `PoisonError::into_inner`;
  `Gate::wait_timeout_while` semantics documented
  ([#22](https://github.com/denis-protivensky/shadow-point/pull/22)).
- Docs split: README trimmed to a scannable core; full guides live in
  `docs/` (`guide.md`, `shared-mode.md`, `integration.md`, `alternatives.md`).
  docs.rs builds with all features so `TokioAsyncGate` renders ([#20](https://github.com/denis-protivensky/shadow-point/pull/20)).

### Fixed
- Lint hygiene: `clippy::ignored_unit_patterns` in tests (`|_, _|` → `|()|`),
  `clippy::doc_markdown` backticks in test doc comments, and `#[must_use]` on
  `ExecSink::try_enter` (an ignored `Option` silently disables re-entry
  suppression). `cargo clippy --all-features --all-targets -- -W
  clippy::pedantic` is now clean.

## [0.2.0] - 2026-09-06

### Added
- Cross-thread sync points: `{$prefix}Sp::install_shared(value)` returns an
  `Arc<{$prefix}SharedSp<T>>`; every worker installs it via
  `SharedSp::install()` inside its own closure (TLS is per-thread), `invoke!`
  then dispatches into the shared state on the firing thread
  ([#4](https://github.com/denis-protivensky/shadow-point/pull/4)).
- `Gate`: reusable boolean rendezvous for synchronous choreography —
  `set`/`clear`/`wait`/`wait_timeout`/`must_wait` ([#4](https://github.com/denis-protivensky/shadow-point/pull/4)).
- Shared-mode sequence parking with `PARK_TIMEOUT` (10 s): a thread whose
  sequence head is a different hook parks on a condvar instead of panicking,
  and a timeout fails the test with a diagnostic (never hangs)
  ([#4](https://github.com/denis-protivensky/shadow-point/pull/4)).

## [0.1.0] - 2026-08-31

### Added
- `define_sp!` macro generating per-value sync-point infrastructure:
  extension trait, hook enum, entry struct with associated hook constants,
  guard with `Deref` and drop-time assertions.
- Guard API: fire-once closures (`.expect(n)` for call-count assertions),
  ordered `sequence(...)` with `_when` predicates and `optional()` entries,
  `every` closures, `expect_calls`.
- `invoke!` macro: compiles away to a no-op in production builds
  (`cfg(test)` evaluated at the call-site crate).
- `SP_TRACE` environment variable: when set, every hook fire logs its name
  and call index to stderr — for discovering expected sequences and call
  counts.
- Zero production cost: the crate resolves no dependencies for default
  feature sets except `paste`.
