//! Regression tests for the single-threaded (guard) API.
//!
//! These pin the private dispatch branches: head-expects suppresses
//! fire-once, predicate-fail leaves the entry in place, ordering panics,
//! per-thread re-entry suppression (including
//! transitive A -> B -> A across two prefixes), and `current_fire()`.
//!
//! The suite existed as zero tests before the cross-thread rework; the
//! behavior here is the contract the rework must preserve.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
mod single {
    shadow_point::define_sp! {
        pub mod single_sp {
            a(value: u32),
            b(value: u32),
            c(value: u32),
        }
    }
}

mod first {
    shadow_point::define_sp! {
        pub mod first_sp {
            ping(value: u32),
        }
    }
}

mod second {
    shadow_point::define_sp! {
        pub mod second_sp {
            ping(value: u32),
        }
    }
}

/// Cloneable counter shared between a test body and captured closures.
#[derive(Clone)]
struct C(Arc<AtomicU32>);

impl C {
    fn new() -> Self {
        Self(Arc::new(AtomicU32::new(0)))
    }
    fn inc(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn get(&self) -> u32 {
        self.0.load(Ordering::SeqCst)
    }
}

fn push(log: &Mutex<String>, s: &str) {
    log.lock().unwrap().push_str(s);
}

#[test]
fn sequence_out_of_order_panics() {
    let g = single::single_sp::guard(());
    g.sequence(|s| {
        // The ordering panic below is the assertion; the guard is forgotten
        // so drop does not add a second panic on top of it.
        s.a(|(), _| {});
        s.b(|(), _| {});
    });
    let r = std::panic::catch_unwind(|| shadow_point::invoke!(single::single_sp, b(1)));
    assert!(
        r.is_err(),
        "firing `b` with `a` at the sequence head must panic"
    );
    assert_ordering_panic(&r, "`b` before `a`", "expected `a` next but `b` fired");
    // Nothing was consumed by the failed fire: `a` is still consumable.
    shadow_point::invoke!(single::single_sp, a(0));
    std::mem::forget(g);
}

#[test]
fn when_predicate_gates_until_match_and_blocks_fire_once() {
    let g = single::single_sp::guard(());
    let steps = C::new();
    let fire_once = C::new();
    g.sequence(|s| {
        s.when(|v| v == 1).a({
            let steps = steps.clone();
            move |(), _| steps.inc()
        });
    });
    g.a({
        let fire_once = fire_once.clone();
        move |(), _| fire_once.inc()
    })
    // The hook fires twice (a(0), a(1)); the one-shot closure runs on
    // neither, because the pending sequence entry suppresses it.
    .fires(2);
    // a(0): predicate fails -> entry stays at the head; fire-once is NOT
    // triggered (the pending entry still expects this hook).
    shadow_point::invoke!(single::single_sp, a(0));
    assert_eq!(steps.get(), 0, "predicate-failed fire must not consume");
    assert_eq!(fire_once.get(), 0, "pending head must suppress fire-once");
    // a(1): predicate passes -> consumed and step runs.
    shadow_point::invoke!(single::single_sp, a(1));
    assert_eq!(steps.get(), 1);
    assert_eq!(fire_once.get(), 0, "fire-once stays suppressed");
    drop(g);
}

#[test]
fn sequence_head_consumes_the_first_fire_and_blocks_fire_once() {
    let g = single::single_sp::guard(());
    let fire_once = C::new();
    let step = C::new();
    g.a({
        let fire_once = fire_once.clone();
        move |(), _| fire_once.inc()
    })
    .fires(2);
    g.sequence(|s| {
        s.a({
            let step = step.clone();
            move |(), _| step.inc()
        });
    });
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, a(1));
    assert_eq!(step.get(), 1, "the sequence consumes the first fire");
    assert_eq!(
        fire_once.get(),
        0,
        "a first fire consumed by the sequence never arms fire-once"
    );
    drop(g);
}

#[test]
fn mismatched_head_with_later_match_panics() {
    let g = single::single_sp::guard(());
    g.sequence(|s| {
        s.a(|(), _| {});
        s.b(|(), _| {});
    });
    // The sequence never skips the head on a mismatched fire: a later
    // matching entry still means an ordering violation.
    let r = std::panic::catch_unwind(|| shadow_point::invoke!(single::single_sp, b(1)));
    assert!(
        r.is_err(),
        "a later match makes the mismatched fire an ordering violation"
    );
    assert_ordering_panic(&r, "`b` before `a`", "expected `a` next but `b` fired");
    std::mem::forget(g);
}

/// Extract the panic payload of a `catch_unwind` result as a borrowed `&str`
/// (String or `&'static str` payloads; other payloads and no-panic are
/// distinguishable sentinels that fail any `contains` assertion).
fn panic_message(r: &std::thread::Result<()>) -> &str {
    match r {
        Err(p) => p
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| p.downcast_ref::<&'static str>().copied())
            .unwrap_or("<non-string panic>"),
        Ok(()) => "<no panic>",
    }
}

static PANIC_HOOK_SERIAL: AtomicBool = AtomicBool::new(false);

#[must_use = "the guard must live until the test finishes"]
struct PanicHookGuard;

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        PANIC_HOOK_SERIAL.store(false, Ordering::Release);
    }
}

/// Serializes tests that replace the process-wide panic hook: a concurrent
/// `set_hook` would steal the other test's hook.
fn panic_hook_guard() -> PanicHookGuard {
    while PANIC_HOOK_SERIAL
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        std::thread::yield_now();
    }
    PanicHookGuard
}

/// Probe for tests that install a process-wide panic hook which re-enters the
/// guard's `sequence`. The hook runs on the panicking thread, so the state is
/// a thread-local.
#[allow(clippy::missing_const_for_thread_local)] // MSRV 1.61: no inline const.
mod hook_probe {
    use super::single;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static GUARD: RefCell<Option<single::single_sp::Guard<()>>> =
            RefCell::new(None);
        static IN_HOOK: Cell<bool> = Cell::new(false);
        static REENTERED: Cell<bool> = Cell::new(false);
        static FAILED: Cell<bool> = Cell::new(false);
        static REPLACED: Cell<bool> = Cell::new(false);
        static WRONG_STEP: Cell<usize> = Cell::new(0);
    }

    pub fn put(g: single::single_sp::Guard<()>) {
        GUARD.with(|slot| *slot.borrow_mut() = Some(g));
    }

    pub fn take() -> single::single_sp::Guard<()> {
        GUARD
            .with(|slot| slot.borrow_mut().take())
            .expect("the guard is in the slot")
    }

    pub fn reentered() -> bool {
        REENTERED.with(|flag| flag.get())
    }

    pub fn failed() -> bool {
        FAILED.with(|flag| flag.get())
    }

    pub fn wrong_steps() -> usize {
        WRONG_STEP.with(|count| count.get())
    }

    /// Installs the hook. On the panic thread it replaces the guard's
    /// sequence and records the outcome; a recursion guard keeps a nested
    /// panic (the regression this probe detects) from re-running it.
    pub fn install() {
        std::panic::set_hook(Box::new(|_| {
            if IN_HOOK.with(|flag| flag.get()) {
                return;
            }
            IN_HOOK.with(|flag| flag.set(true));
            GUARD.with(|slot| {
                let slot = slot.borrow();
                if let Some(g) = slot.as_ref() {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        g.sequence(|_| {});
                    }));
                    REENTERED.with(|flag| flag.set(true));
                    if outcome.is_err() {
                        FAILED.with(|flag| flag.set(true));
                    }
                }
            });
            IN_HOOK.with(|flag| flag.set(false));
        }));
    }

    /// Installs a hook that replaces the queue with a different gated `a` on
    /// its first call, then clears it. The replacement's predicate is a
    /// different `Rc`, so a dispatch check that matched only the hook name
    /// would consume it and run the wrong step; the identity check must
    /// diagnose the change instead.
    pub fn install_with_replacement_head() {
        std::panic::set_hook(Box::new(|_| {
            if IN_HOOK.with(|flag| flag.get()) {
                return;
            }
            IN_HOOK.with(|flag| flag.set(true));
            GUARD.with(|slot| {
                let slot = slot.borrow();
                if let Some(g) = slot.as_ref() {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if REPLACED.with(|flag| flag.replace(true)) {
                            g.sequence(|_| {});
                        } else {
                            g.sequence(|s| {
                                s.when(|_: u32| -> bool { false })
                                    .a(|(), _| WRONG_STEP.with(|count| count.set(count.get() + 1)));
                            });
                        }
                    }));
                    REENTERED.with(|flag| flag.set(true));
                    if outcome.is_err() {
                        FAILED.with(|flag| flag.set(true));
                    }
                }
            });
            IN_HOOK.with(|flag| flag.set(false));
        }));
    }
}

/// Pins the ordering-violation panic: the frozen prefix plus the
/// parameterized tail (`expected `{}` next but `{}` fired`), so
/// swapped/garbled hook names are caught, not just the prefix.
fn assert_ordering_panic(r: &std::thread::Result<()>, what: &str, tail: &str) {
    let msg = panic_message(r);
    assert!(
        msg.contains("sync point ordering violation") && msg.contains(tail),
        "unexpected panic for {what} (want tail {tail:?}): {msg:?}"
    );
}

#[test]
#[should_panic(expected = "sequence not fully consumed: 1 entry remaining [c]")]
fn trailing_unconsumed_entry_fails_at_drop() {
    let g = single::single_sp::guard(());
    g.sequence(|s| {
        s.a(|(), _| {}).b(|(), _| {}).c(|(), _| {});
    });
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, b(0));
    // `c` never fires; every entry is mandatory, so drop asserts.
    drop(g);
}

#[test]
fn fire_once_runs_once_and_fires_pass() {
    let g = single::single_sp::guard(());
    let runs = C::new();
    let every = C::new();
    g.a({
        let runs = runs.clone();
        move |(), _| runs.inc()
    })
    .fires(3);
    g.every(|e| {
        e.a({
            let every = every.clone();
            move |(), _| every.inc()
        });
    });
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, a(1));
    shadow_point::invoke!(single::single_sp, a(2));
    assert_eq!(runs.get(), 1, "fire-once runs exactly once");
    assert_eq!(every.get(), 3, "every runs per fire");
    drop(g);
}

#[test]
#[should_panic(expected = "fired 2 time(s), expected 3")]
fn fires_mismatch_panics_at_drop() {
    let g = single::single_sp::guard(());
    g.fires(single::single_sp::a, 3);
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, a(1));
    // Explicit drop: the assertion panic originates here, inside the scope.
    drop(g);
}

// The drop assertions must not turn a test failure into a process abort.
//
// A panic raised while the thread is already unwinding is a double panic,
// and a double panic aborts the whole process: the harness stops
// reporting, every test that had not started is lost, and the real
// failure — the test's own panic — is buried under the abort. So when
// `assert_fires` runs during unwinding it prints the same diagnostic
// instead of raising it, and the assertion still fires normally on the
// clean-exit path.
//
// These tests are the in-process shape of that contract: the guarded
// value is dropped by an unwind the test starts on purpose, and the
// `catch_unwind` returns instead of the binary aborting. Without the
// fix the whole test binary dies on SIGABRT rather than reporting a
// single failed test — which is exactly why the regression can only be
// pinned this way, not asserted as a `JoinHandle` error.

#[test]
fn guard_drop_assertion_does_not_abort_while_unwinding() {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let g = single::single_sp::guard(());
        g.sequence(|q| {
            q.a(|_, _| ());
        });
        // Fail while the guard is still alive: its Drop runs during the
        // unwinding, with the mandatory sequence entry unconsumed.
        panic!("the test's own failure");
    }));
    assert!(
        outcome.is_err(),
        "the scenario failed as designed, and the drop rode it out"
    );
    // The TLS install of this thread was restored by that Drop: a fire
    // now dispatches to the default no-op, so a fresh guard can assert
    // normally again — the unwind path left no half-installed state.
    let g = single::single_sp::guard(());
    g.sequence(|q| {
        q.a(|_, _| ());
    });
    shadow_point::invoke!(single::single_sp, a(1));
    drop(g);
}

#[test]
fn fires_mismatch_assertion_does_not_abort_while_unwinding() {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let g = single::single_sp::guard(());
        g.fires(single::single_sp::a, 3);
        shadow_point::invoke!(single::single_sp, a(0));
        panic!("the test's own failure");
    }));
    assert!(
        outcome.is_err(),
        "the count mismatch was reported, not raised"
    );
}

#[test]
fn unwinding_assertion_prints_the_diagnostic() {
    if std::env::var("SP_UNWIND_CHILD").is_ok() {
        let g = single::single_sp::guard(());
        g.fires(single::single_sp::a, 3);
        shadow_point::invoke!(single::single_sp, a(0));
        panic!("the test's own failure");
    }
    let exe = std::env::current_exe().expect("the test binary path");
    let output = std::process::Command::new(exe)
        .arg("--exact")
        .arg("unwinding_assertion_prints_the_diagnostic")
        .arg("--nocapture")
        .env("SP_UNWIND_CHILD", "1")
        .output()
        .expect("the child test runs");
    assert!(
        !output.status.success(),
        "the child test must fail on its own panic"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fired 1 time(s), expected 3"),
        "the drop assertion is printed with its payload: {stderr}"
    );
    assert!(
        stderr.contains("(while unwinding)"),
        "the printed assertion says why it was not raised: {stderr}"
    );
}

#[test]
fn failed_verify_owns_the_unreached_mismatch() {
    if std::env::var("SP_VERIFY_TWO_CHILD").is_ok() {
        let g = single::single_sp::guard(());
        g.fires(single::single_sp::a, 5);
        g.fires(single::single_sp::b, 6);
        g.verify();
    }
    let exe = std::env::current_exe().expect("the test binary path");
    let output = std::process::Command::new(exe)
        .arg("--exact")
        .arg("failed_verify_owns_the_unreached_mismatch")
        .arg("--nocapture")
        .env("SP_VERIFY_TWO_CHILD", "1")
        .output()
        .expect("the child test runs");
    assert!(
        !output.status.success(),
        "the child test must fail on the verify panic"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("hook `a` fired 0 time(s), expected 5"),
        "verify reports the first mismatch: {stderr}"
    );
    assert!(
        !stderr.contains("hook `b`"),
        "Drop must not report the mismatch verify did not reach: {stderr}"
    );
}

/// The clean-exit path keeps its teeth: a test that ends with an
/// unconsumed sequence still fails, on a thread that is not unwinding.
/// Pinned beside the unwind tests because both readings of `panicking()`
/// are one branch, and only fixing the loud half would be the real bug.
#[test]
#[should_panic(expected = "sequence not fully consumed")]
fn unconsumed_sequence_still_panics_on_a_clean_exit() {
    let g = single::single_sp::guard(());
    g.sequence(|q| {
        q.a(|_, _| ());
    });
    drop(g);
}

/// A second `sequence` call replaces the deque instead of appending to it:
/// the first registration's steps must not survive and strand a drop
/// assertion, and the second registration must be the only one enforced.
#[test]
fn second_sequence_replaces_the_first() {
    let log: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let g = single::single_sp::guard(());
    g.sequence(|q| {
        q.a({
            let log = log.clone();
            move |_, _| log.lock().unwrap().push("first-a")
        });
        q.b(|_, _| panic!("the first registration must be gone"));
    });
    g.sequence(|q| {
        q.b({
            let log = log.clone();
            move |_, _| log.lock().unwrap().push("second-b")
        });
    });
    // Only the replacement is in force: `b` is the head now, and a fire of
    // `a` matches no entry at all (it falls through, it does not consume).
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, b(1));
    drop(g);
    assert_eq!(
        log.lock().unwrap().clone(),
        vec!["second-b"],
        "the first registration ran nothing, and the head was the replacement's"
    );
}

#[test]
fn nested_invoke_of_same_sp_is_suppressed() {
    let g = single::single_sp::guard(());
    let outer = C::new();
    g.a({
        let outer = outer.clone();
        move |(), _| {
            outer.inc();
            // Nested dispatch of the same hook on the same thread:
            // suppressed before it counts or re-runs.
            shadow_point::invoke!(single::single_sp, a(9));
        }
    });
    g.fires(single::single_sp::a, 1);
    shadow_point::invoke!(single::single_sp, a(0));
    assert_eq!(outer.get(), 1, "nested invoke must not re-run the closure");
    drop(g);
}

#[test]
fn transitive_reentry_across_prefixes_a_b_a() {
    let first = first::first_sp::guard(());
    let second = second::second_sp::guard(());
    let log = Arc::new(Mutex::new(String::new()));
    first.sequence(|s| {
        s.ping({
            let log = log.clone();
            move |(), _| {
                push(&log, "A-");
                shadow_point::invoke!(second::second_sp, ping(0));
                push(&log, "-a");
            }
        });
    });
    second.ping({
        let log = log.clone();
        move |(), _| {
            push(&log, "B-");
            // Inner `First::ping` from within `Second::ping` must be
            // suppressed: the outer A is still dispatching on this thread
            // (per-sync-point re-entry, not a single global slot).
            shadow_point::invoke!(first::first_sp, ping(0));
            push(&log, "-b");
        }
    });
    first.fires(first::first_sp::ping, 1);
    second.fires(second::second_sp::ping, 1);
    shadow_point::invoke!(first::first_sp, ping(0));
    assert_eq!(*log.lock().unwrap(), "A-B--b-a");
    drop(first);
    drop(second);
}

#[test]
fn deref_and_current_fire() {
    struct V {
        n: u32,
    }
    assert!(
        shadow_point::current_fire().is_none(),
        "no fire outside a hook"
    );

    let g = single::single_sp::guard(V { n: 42 });
    assert_eq!(g.n, 42, "guard derefs to the value");
    g.a(|v, arg| {
        assert_eq!(v.n, 42);
        assert_eq!(arg, 7);
        let f = shadow_point::current_fire().expect("fire info inside the hook");
        assert_eq!(f.hook, "a");
        assert_eq!(f.index, 0, "first fire has zero-based index 0");
    });
    // trailing comma in invoke! is supported:
    shadow_point::invoke!(single::single_sp, a(7,));
    assert!(
        shadow_point::current_fire().is_none(),
        "fire info restored after the dispatch"
    );
    drop(g);
}

/// The cost the print-instead-of-raise trade accepts, pinned as a feature:
/// `thread::panicking()` is true inside a `#[should_panic]` test too — the
/// test unwinds by design, with no first failure behind it — so an
/// incomplete scenario there passes with the assertion printed, not raised.
/// The alternative was a double-panic abort of the whole binary (measured
/// on a real consumer: one failing sp-test reported 3 of 73 tests and died
/// on SIGABRT), so this is a deliberate, documented trade. If this test
/// ever fails, the print path silently became a raise again.
#[test]
#[should_panic(expected = "expected panic")]
fn should_panic_test_passes_with_an_incomplete_scenario() {
    let g = single::single_sp::guard(());
    g.sequence(|q| {
        q.a(|_, _| ());
    });
    // The guard is still alive: its drop assertions run while unwinding,
    // are printed, and cannot abort — so the expected panic is what the
    // harness sees, and the test passes.
    panic!("expected panic");
}

/// The way a scenario keeps its teeth across an expected panic: drop the
/// guard before panicking, and the assertion raises on the clean path,
/// aborting none of the reporting. Pinned so the escape hatch the docs
/// recommend is a behavior, not a hope.
#[test]
fn guard_dropped_before_the_expected_panic_still_asserts() {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let g = single::single_sp::guard(());
        g.sequence(|q| {
            q.a(|_, _| ());
        });
        drop(g); // the assertion raises here, on a clean thread
        panic!("unreachable");
    }));
    let msg = panic_message(&outcome);
    assert!(
        msg.starts_with("sync point sequence not fully consumed"),
        "the raise is the drop-time assertion itself, and its custom message \
         is the payload (the escape hatch must not degrade into a wrapper \
         that only 'mentions' the assertion): {msg:?}"
    );
}

/// The raised path's payload, pinned for both assertion kinds, because
/// consumers match on it. The sequence path went `assert!(cond, msg)` →
/// `panic!(msg)` — the bare message, the same payload; the count path went
/// `assert_eq!` → `panic!` and was put back to `assert_eq!` after review
/// caught the loss of the `left == right` wrapper. An assertion that now
/// prints instead of raising also lands here on the clean path, so the
/// pin holds without unwinding.
#[test]
fn raised_assertions_keep_their_payload_shape() {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let g = single::single_sp::guard(());
        g.fires(single::single_sp::a, 3);
        shadow_point::invoke!(single::single_sp, a(0));
        drop(g);
    }));
    let msg = panic_message(&outcome);
    // The wrapper's own wording is version-dependent — stable prints
    // "assertion `left == right` failed" and the MSRV toolchain prints
    // "assertion failed: `(left == right)`" with backticked values — so pin
    // the two properties that hold under both: the wrapper is present at all
    // (a bare-message payload would mean the count path regressed to
    // `panic!`), and the custom message consumers match is byte-for-byte in
    // its place.
    assert!(
        msg.starts_with("assertion") && msg.contains("left") && msg.contains("right"),
        "the count path lost its assert_eq! wrapper: {msg:?}"
    );
    assert!(
        msg.contains(
            "sync point hook `a` fired 1 time(s), expected 3 (installed at tests/single_thread.rs:"
        ),
        "the count path's custom message changed: {msg:?}"
    );

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let g = single::single_sp::guard(());
        g.sequence(|q| {
            q.a(|_, _| ());
        });
        drop(g);
    }));
    let msg = panic_message(&outcome);
    assert!(
        msg.starts_with("sync point sequence not fully consumed"),
        "the sequence path must raise the bare message, no wrapper: {msg:?}"
    );
}

// ── Reclamation ──────────────────────────────────────────────────────
//
// The state used to be `Box::leak`ed, so the guarded value's `Drop` never
// ran: a test could not assert on a destructor, and a capture inside a
// registration lived until the process did. Both are now observable; the
// destructor and capture cases below fail against the leaked build.

/// A guarded value whose `Drop` sets a flag, so a test can see the release
/// without holding a strong handle to the value itself.
struct MarksDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for MarksDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn the_guarded_value_is_dropped_when_the_guard_drops() {
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let g = single::single_sp::guard(MarksDrop(flag.clone()));
    assert!(
        !flag.load(std::sync::atomic::Ordering::SeqCst),
        "the value is alive while the guard is"
    );
    drop(g);
    assert!(
        flag.load(std::sync::atomic::Ordering::SeqCst),
        "guard drop released the last reference: the destructor ran"
    );
}

#[test]
fn a_weak_guard_does_not_keep_the_value_alive() {
    // The shape the guide recommends for asserting a destructor: T is the
    // Weak, so the state holds no strong reference, and the test alone
    // decides when the value goes.
    let v = Arc::new(());
    let w = Arc::downgrade(&v);
    let g = single::single_sp::guard(w.clone());
    assert!(w.upgrade().is_some(), "the test holds the value alive");
    drop(g);
    assert!(w.upgrade().is_some(), "the guard was not the last owner");
    drop(v);
    assert!(w.upgrade().is_none(), "nothing leaked kept it alive");
}

#[test]
fn a_captured_handle_is_freed_with_the_state() {
    // The leak's other half: a closure an `every` registration holds is
    // never consumed, so under `Box::leak` its captures were immortal.
    let seen = Arc::new(Mutex::new(Vec::new()));
    {
        let g = single::single_sp::guard(());
        let s = seen.clone();
        g.every(|q| {
            q.a(move |(), _| s.lock().unwrap().push(1));
        });
        shadow_point::invoke!(single::single_sp, a(0));
        assert_eq!(seen.lock().unwrap().len(), 1);
        drop(g);
    }
    // The registration's clone of `seen` is gone with the state; the only
    // reference left is this test's.
    assert_eq!(
        Arc::strong_count(&seen),
        1,
        "the every closure's capture was not released — the state still leaks"
    );
}

#[test]
fn a_fire_once_that_never_fired_is_freed_with_the_state() {
    let held = Arc::new(Mutex::new(0u32));
    let g = single::single_sp::guard(());
    let h = held.clone();
    g.a(move |(), _| drop(h)).fires(0); // registered, never fired
    drop(g);
    assert_eq!(
        Arc::strong_count(&held),
        1,
        "an unconsumed fire-once slot kept its capture alive"
    );
}

#[test]
fn install_inside_a_hook_and_a_reinstall_do_not_break_dispatch() {
    // `with_dyn` must not call out through a live `RefCell` borrow: a hook
    // that installs (or drops) a guard takes the same TLS slot mutably, and
    // a live borrow would turn that into a harness-owned panic.
    let outer_hits = Arc::new(Mutex::new(0u32));
    let g = single::single_sp::guard(());
    let o = outer_hits.clone();
    g.every(|q| {
        q.a(move |(), _| {
            *o.lock().unwrap() += 1;
            // A nested install on the same thread, dropped inside the fire.
            let inner = single::single_sp::guard(());
            inner.b(|(), _| ());
            shadow_point::invoke!(single::single_sp, b(0));
            drop(inner);
        });
    });
    g.sequence(|q| {
        q.a(|(), _| ());
    });
    shadow_point::invoke!(single::single_sp, a(0));
    assert_eq!(
        *outer_hits.lock().unwrap(),
        1,
        "the hook re-entered TLS safely"
    );
    drop(g);
    // And the thread's dispatch is clean afterwards: a fresh install works.
    let g2 = single::single_sp::guard(());
    g2.sequence(|q| {
        q.a(|(), _| ());
    });
    shadow_point::invoke!(single::single_sp, a(1));
    drop(g2);
}

#[test]
fn reuses_of_the_state_address_do_not_suppress_a_live_dispatch() {
    // Re-entry suppression keys on the state's ADDRESS. Reclamation makes
    // an address free to be handed to the next install, so a stale frame
    // could suppress a fire that belongs to a different, live state. The
    // dispatch holds a strong count for its whole duration, which is what
    // prevents that; this loop is the shape that would catch it.
    for i in 0..200 {
        let g = single::single_sp::guard(i);
        let hits = Arc::new(Mutex::new(0u32));
        let h = hits.clone();
        g.every(|q| {
            q.a(move |v, _| {
                *h.lock().unwrap() += 1;
                assert_eq!(*v, i, "the fire reached the state that owns it");
            });
        });
        shadow_point::invoke!(single::single_sp, a(0));
        assert_eq!(*hits.lock().unwrap(), 1, "iteration {i} suppressed");
        drop(g);
    }
}

#[test]
#[should_panic(expected = "fired 0 time(s), expected 1")]
fn dropping_the_outer_guard_first_detaches_the_inner() {
    let outer = single::single_sp::guard(());
    outer.fires(single::single_sp::a, 0);
    let inner = single::single_sp::guard(());
    inner.fires(single::single_sp::a, 1);
    drop(outer);
    shadow_point::invoke!(single::single_sp, a(0));
    drop(inner);
}

#[test]
fn stacked_installs_release_the_inner_and_keep_the_outer_alive() {
    // The outer state lives on through the inner guard's `old` handle: the
    // outer fires must still reach it after the inner scope closes.
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let outer = single::single_sp::guard(MarksDrop(flag.clone()));
    let hits = Arc::new(Mutex::new(0u32));
    let h = hits.clone();
    outer.every(|q| {
        q.a(move |_, _| *h.lock().unwrap() += 1);
    });
    shadow_point::invoke!(single::single_sp, a(0));
    {
        let inner = single::single_sp::guard(());
        inner.sequence(|q| {
            q.b(|(), _| ());
        });
        shadow_point::invoke!(single::single_sp, b(0));
        drop(inner);
        assert!(
            !flag.load(std::sync::atomic::Ordering::SeqCst),
            "dropping the inner guard must not release the outer state"
        );
    }
    shadow_point::invoke!(single::single_sp, a(0));
    assert_eq!(*hits.lock().unwrap(), 2, "the outer install survived");
    drop(outer);
    assert!(
        flag.load(std::sync::atomic::Ordering::SeqCst),
        "the outer value is freed when its own guard goes"
    );
}

#[test]
fn an_unwinding_guard_does_not_run_the_value_destructor() {
    // Step 3 of the drop order leaks on an unwinding thread on purpose: a
    // guarded value whose `Drop` panics would double-panic and abort. Here
    // the destructor must NOT run at all, and the run must survive.
    static DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    struct CountsDrops;
    impl Drop for CountsDrops {
        fn drop(&mut self) {
            DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let before = DROPS.load(std::sync::atomic::Ordering::SeqCst);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _g = single::single_sp::guard(CountsDrops);
        panic!("the test's own failure");
    }));
    assert!(outcome.is_err(), "the scenario failed as designed");
    assert_eq!(
        DROPS.load(std::sync::atomic::Ordering::SeqCst),
        before,
        "the guarded value must be forgotten while unwinding, not dropped"
    );
}

#[test]
fn an_assertion_panic_does_not_run_the_value_destructor_mid_unwind() {
    // The drop assertions are OUR panic and fire on a clean thread, so
    // `Owner::drop` unwinds out of `assert_fires` rather than entering it
    // with `panicking()` already true. The state must be out of the implicit
    // drop path by then: a plain local `Rc` would be freed by that unwind,
    // running `T::drop` mid-unwind — a second panic if the destructor raises,
    // i.e. exactly the abort the assertion order exists to prevent.
    static DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    struct CountsDrops;
    impl Drop for CountsDrops {
        fn drop(&mut self) {
            DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let before = DROPS.load(std::sync::atomic::Ordering::SeqCst);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let g = single::single_sp::guard(CountsDrops);
        g.sequence(|q| {
            q.a(|_, _| ()); // left unconsumed: the drop assertion raises
        });
        drop(g);
    }));
    let err = outcome.expect_err("the unconsumed sequence fails the test");
    let msg = err
        .downcast_ref::<String>()
        .expect("a formatted panic message");
    assert!(
        msg.contains("sequence not fully consumed"),
        "the assertion is the failure, not the destructor: {msg}"
    );
    assert_eq!(
        DROPS.load(std::sync::atomic::Ordering::SeqCst),
        before,
        "the state must leak when its own assertion unwinds, not free `T`"
    );
}

#[test]
fn fire_once_without_a_count_expects_exactly_one() {
    let g = single::single_sp::guard(());
    g.a(|(), _| ());
    shadow_point::invoke!(single::single_sp, a(0));
    drop(g);
}

#[test]
#[should_panic(expected = "fired 0 time(s), expected 1")]
fn fire_once_default_rejects_no_fire() {
    let g = single::single_sp::guard(());
    g.a(|(), _| ());
    drop(g);
}

#[test]
#[should_panic(expected = "fired 2 time(s), expected 1")]
fn fire_once_default_rejects_a_second_fire() {
    let g = single::single_sp::guard(());
    g.a(|(), _| ());
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, a(1));
    drop(g);
}

#[test]
fn explicit_count_before_registration_wins() {
    let g = single::single_sp::guard(());
    g.fires(single::single_sp::a, 2);
    g.a(|(), _| ());
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, a(1));
    drop(g);
}

#[test]
fn explicit_count_after_registration_wins() {
    let g = single::single_sp::guard(());
    g.a(|(), _| ()).fires(2);
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, a(1));
    drop(g);
}

#[test]
fn explicit_fires_last_call_wins() {
    let g = single::single_sp::guard(());
    g.fires(single::single_sp::a, 1);
    g.fires(single::single_sp::a, 2);
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, a(1));
    drop(g);
}

#[test]
fn a_second_registration_keeps_the_explicit_count() {
    let g = single::single_sp::guard(());
    let calls = C::new();
    g.a(|(), _| ()).fires(2);
    // The last registration replaces the closure; it must not reset the
    // count slot back to the default one.
    g.a({
        let calls = calls.clone();
        move |(), _| calls.inc()
    });
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, a(1));
    assert_eq!(
        calls.get(),
        1,
        "the replacement closure runs on the first fire"
    );
    drop(g);
}

#[test]
fn standalone_fires_zero_accepts_no_fire() {
    let g = single::single_sp::guard(());
    g.fires(single::single_sp::a, 0);
    drop(g);
}

#[test]
#[should_panic(expected = "fired 1 time(s), expected 0")]
fn standalone_fires_zero_rejects_a_fire() {
    let g = single::single_sp::guard(());
    g.fires(single::single_sp::a, 0);
    shadow_point::invoke!(single::single_sp, a(0));
    drop(g);
}

#[test]
#[should_panic(expected = "fired 2 time(s), expected 1")]
fn every_and_fire_once_default_counts() {
    let g = single::single_sp::guard(());
    let hits = C::new();
    let hits2 = hits.clone();
    g.every(|e| {
        e.a(move |(), _| hits2.inc());
    });
    g.a(|(), _| ());
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, a(1));
    assert_eq!(hits.get(), 2, "every runs on both fires");
    drop(g);
}

#[test]
fn verify_fails_before_drop_and_skips_the_value_destructor() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let g = single::single_sp::guard(DropFlag(dropped.clone()));
    g.fires(single::single_sp::a, 7);
    let r = catch_unwind(AssertUnwindSafe(|| g.verify()));
    let err = r.expect_err("verify must fail before drop");
    let msg = err
        .downcast_ref::<String>()
        .expect("a formatted panic message");
    assert!(msg.contains("fired 0 time(s), expected 7"), "{msg}");
    assert!(
        !dropped.load(Ordering::SeqCst),
        "a failed verify unwinds before the value's Drop"
    );
    // The failed verify left the state inconsistent; keep the guard alive
    // rather than release the state and run the value's destructor,
    // contradicting the assertion above. Drop's own assertions are skipped
    // after the failed verify (pinned by the next test).
    std::mem::forget(g);
}

#[test]
fn a_failed_verify_is_not_reported_again_by_drop() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    let g = single::single_sp::guard(());
    g.fires(single::single_sp::a, 7);
    let r = catch_unwind(AssertUnwindSafe(|| g.verify()));
    assert!(r.is_err(), "verify must fail");
    // A caught verify failure still leaves the guard alive; Drop must skip
    // its remaining assertions rather than report the mismatch again.
    drop(g);
}

#[test]
fn verify_rejects_an_extra_fire() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    let g = single::single_sp::guard(());
    g.a(|(), _| ()); // default: exactly one hook fire
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, a(1));
    let r = catch_unwind(AssertUnwindSafe(|| g.verify()));
    let err = r.expect_err("verify must reject the second fire");
    let msg = err
        .downcast_ref::<String>()
        .expect("a formatted panic message");
    assert!(msg.contains("fired 2 time(s), expected 1"), "{msg}");
    drop(g); // Drop skips its assertions after the failed verify
}

#[test]
fn verify_panic_points_at_the_caller() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    let _hook = panic_hook_guard();
    let g = single::single_sp::guard(());
    // A marker no neighboring test uses: the hook is process-global while
    // this test has it installed, so another test's panic must not match.
    g.fires(single::single_sp::a, 7_777_777);
    let slot = Arc::new(Mutex::new(None::<String>));
    let prev = std::panic::take_hook();
    {
        let slot = slot.clone();
        std::panic::set_hook(Box::new(move |info| {
            let ours = info
                .payload()
                .downcast_ref::<String>()
                .map_or(false, |m| m.contains("expected 7777777"));
            if ours {
                if let Some(loc) = info.location() {
                    *slot.lock().unwrap() = Some(loc.file().to_string());
                }
            }
        }));
    }
    let r = catch_unwind(AssertUnwindSafe(|| g.verify()));
    std::panic::set_hook(prev);
    assert!(r.is_err(), "verify must fail");
    let file = slot
        .lock()
        .unwrap()
        .clone()
        .expect("the hook saw the panic location");
    assert!(
        file.ends_with("tests/single_thread.rs"),
        "verify must report the caller, not src/lib.rs: {file}"
    );
    std::mem::forget(g);
}

/// D28: `invoke!` is a block expression, legal in expression position — not
/// just a statement. Each form below must compile AND dispatch (the hook
/// counts prove the fire happened, not merely that the syntax was accepted).
#[test]
fn invoke_is_an_expression() {
    let g = single::single_sp::guard(());
    let fires = C::new();
    // `every` runs on each fire (fire-once would run only on counter 0), so
    // the count proves every expression form actually dispatched.
    let f = fires.clone();
    g.every(|e| {
        e.a(move |(), _| f.inc());
    });
    g.fires(single::single_sp::a, 4);

    // let-binding: a statement cannot sit in a `let` initializer, so this
    // compiling proves `invoke!` is an expression evaluating to `()`.
    let () = shadow_point::invoke!(single::single_sp, a(0));
    // if-branch expression.
    let _ = if true {
        shadow_point::invoke!(single::single_sp, a(1));
        5
    } else {
        6
    };
    // closure body (the form the old statement-only macro could not take).
    let run = || shadow_point::invoke!(single::single_sp, a(2));
    run();
    // match-arm expression (two arms: a real expression slot).
    let pick = 0;
    match pick {
        0 => shadow_point::invoke!(single::single_sp, a(3)),
        _ => shadow_point::invoke!(single::single_sp, a(3)),
    }

    assert_eq!(
        fires.get(),
        4,
        "all four expression-position fires dispatched"
    );
    g.verify();
}

/// D26: hook names that mirror fixed machinery names stay legal. The fixed
/// fields live in `StateFixed`, the generated per-hook fields in `StateRegs`
/// (both unnamed fields of `State`), shared dispatch machinery (`SequenceHead`,
/// `PredicateBusy`, `predicate_reentry_panic`, `sequence_changed_panic`) sits
/// in the crate root like
/// `ExecSink`, the fixed free functions sit in `__sp_impl`, and the generated
/// per-hook functions live in `__sp_hooks` — so a hook may carry any of those
/// names. This sync point declares one hook
/// per fixed internal name (fields, free functions, types, the name table);
/// compiling it is half the assertion, firing every hook through `invoke!`
/// and verifying the counts is the other half. The 7 reserved public names
/// are pinned by `ci/reserved-name` instead.
mod free_names {
    shadow_point::define_sp! {
        pub mod free_sp {
            // StateFixed fields and the State wrapper's own names — every
            // one of them is a legal hook name now.
            __sp_value(),
            __sp_fixed(),
            fixed(),
            __sp_every(),
            __sp_sequence(),
            __sp_installed_at(),
            __sp_calls(),
            __sp_expected(),
            __sp_reported(),
            __sp_predicate_busy(),
            // fixed free functions and constructors
            new_state(),
            new_owner(),
            owner_state(),
            guard_state(),
            bump_call(),
            set_expected(),
            set_expected_if_unset(),
            build_sequence(),
            borrow_sequence(),
            set_every(),
            assert_fires(),
            report_mismatch(),
            report_while_unwinding(),
            // crate-root hidden dispatch machinery
            SequenceHead(),
            PredicateBusy(),
            predicate_reentry_panic(),
            sequence_changed_panic(),
            // the name table and its accessor
            __SP_NAMES(),
            __sp_name(),
            // fixed types and modules (type namespace vs hook constants)
            State(),
            StateFixed(),
            StateRegs(),
            Owner(),
            Guard(),
            Hooks(),
            Default(),
            TL(),
            DEFAULT(),
            __sp_impl(),
            __sp_hooks(),
            // formerly-colliding plain names from earlier review rounds
            value(),
            state(),
            new(),
            hook(),
            f(),
            NAMES(),
            name(),
            calls(),
            expected(),
        }
    }
}

#[test]
fn machinery_names_are_legal_hook_names() {
    let fires = C::new();
    let g = free_names::free_sp::guard(0u32);
    // Every hook fires exactly once; each closure bumps the shared counter.
    macro_rules! register_and_fire {
        ($($hook:ident),+ $(,)?) => {
            $(
                {
                    let fires = fires.clone();
                    g.$hook(move |_| fires.inc());
                }
                shadow_point::invoke!(free_names::free_sp, $hook());
            )+
        };
    }
    register_and_fire!(
        __sp_value,
        __sp_fixed,
        fixed,
        __sp_every,
        __sp_sequence,
        __sp_installed_at,
        __sp_calls,
        __sp_expected,
        __sp_reported,
        new_state,
        new_owner,
        owner_state,
        guard_state,
        bump_call,
        set_expected,
        set_expected_if_unset,
        build_sequence,
        set_every,
        assert_fires,
        report_mismatch,
        report_while_unwinding,
        __SP_NAMES,
        __sp_name,
        State,
        StateFixed,
        StateRegs,
        Owner,
        Guard,
        Hooks,
        Default,
        TL,
        DEFAULT,
        __sp_impl,
        __sp_hooks,
        value,
        state,
        new,
        hook,
        f,
        NAMES,
        name,
        calls,
        expected,
    );
    assert_eq!(fires.get(), 43, "every machinery-named hook dispatched");
    g.verify();
}

/// The guard never leaves its thread, so neither `T` nor the dispatch
/// closures need `Send`/`Sync`: `Rc`/`RefCell` state and captures compile
/// and run. (The compile-fail doctest still pins `Guard: !Send`.)
#[test]
fn non_send_state_and_dispatch_captures_are_legal() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let hits = Rc::new(RefCell::new([0u32; 3]));
    let g = single::single_sp::guard(Rc::new(RefCell::new(0u32)));

    let once = hits.clone();
    g.a(move |value, _| {
        assert_eq!(*value.borrow(), 0);
        once.borrow_mut()[0] += 1;
    });

    let every = hits.clone();
    g.every(move |e| {
        e.a(move |_, _| every.borrow_mut()[1] += 1);
    });

    let seq = hits.clone();
    g.sequence(move |s| {
        s.b(move |_, _| seq.borrow_mut()[2] += 1);
    });

    g.fires(single::single_sp::b, 1);
    shadow_point::invoke!(single::single_sp, a(0));
    shadow_point::invoke!(single::single_sp, b(0));
    g.verify();
    assert_eq!(*hits.borrow(), [1, 1, 1]);
}

/// Installs a guard at the caller's location and returns it with that
/// location, so a diagnostic's `installed at` is asserted without `line!`
/// arithmetic.
#[track_caller]
fn guard_at_caller() -> (
    single::single_sp::Guard<()>,
    &'static std::panic::Location<'static>,
) {
    (single::single_sp::guard(()), std::panic::Location::caller())
}

/// Drives one gated `a` fire through a predicate that re-enters the guard.
/// `reenter` must trip the documented diagnostic. Afterwards the sequence is
/// replaced (breaking the Rc cycle `predicate -> slot -> Guard -> state ->
/// sequence`) and the guard drops clean.
#[track_caller]
fn assert_predicate_reentry(reenter: fn(&single::single_sp::Guard<()>)) {
    use std::cell::RefCell;
    use std::rc::Rc;

    let (g, site) = guard_at_caller();
    let slot: Rc<RefCell<Option<single::single_sp::Guard<()>>>> = Rc::new(RefCell::new(None));
    let registered = slot.clone();
    g.sequence(move |s| {
        s.when(move |_: u32| {
            let slot = registered.borrow();
            let g = slot.as_ref().expect("the guard is in the slot");
            reenter(g);
            true
        })
        .a(|(), _| ());
    });
    *slot.borrow_mut() = Some(g);

    let r = std::panic::catch_unwind(|| shadow_point::invoke!(single::single_sp, a(0)));
    let msg = panic_message(&r);
    assert!(msg.contains("shadow-point:"), "{msg}");
    assert!(msg.contains("inside a `when` predicate"), "{msg}");
    assert!(msg.contains("pure check"), "{msg}");
    assert!(
        msg.contains(&format!("installed at {site}")),
        "want the guard(...) site {site}: {msg}"
    );
    assert!(
        !msg.contains("BorrowMutError"),
        "a bare RefCell panic leaked: {msg}"
    );

    let g = slot.borrow_mut().take().expect("the guard is in the slot");
    g.sequence(|s| {
        s.a(|(), _| ());
    });
    shadow_point::invoke!(single::single_sp, a(0));
    g.verify();
    drop(g);
}

#[test]
fn when_predicate_reentering_sequence_panics_with_domain_message() {
    assert_predicate_reentry(|g| {
        g.sequence(|s| {
            s.c(|(), _| ());
        });
    });
}

#[test]
fn when_predicate_reentering_verify_panics_with_domain_message() {
    assert_predicate_reentry(|g| g.verify());
}

/// A predicate panic unwinds out of dispatch; the gated entry stays at the
/// head, and a later clean drop reports it rather than a borrow error.
#[test]
fn panicking_when_predicate_leaves_the_sequence_trail() {
    let g = single::single_sp::guard(());
    g.sequence(|s| {
        s.when(|_: u32| -> bool { panic!("predicate boom") })
            .a(|(), _| ());
    });
    let r = std::panic::catch_unwind(|| shadow_point::invoke!(single::single_sp, a(0)));
    assert_eq!(panic_message(&r), "predicate boom");

    let d = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(g)));
    let msg = panic_message(&d);
    assert!(msg.contains("sequence not fully consumed"), "{msg}");
    assert!(!msg.contains("inside a `when` predicate"), "{msg}");
}

/// Replacing a sequence destroys the old queue after the borrow is released:
/// a captured value whose `Drop` re-enters `sequence` must not see a borrow
/// conflict, and its registration is the one that stays installed.
#[test]
fn replaced_sequence_is_dropped_outside_the_borrow() {
    use std::cell::RefCell;
    use std::rc::Rc;

    struct ReenterOnDrop(Rc<RefCell<Option<single::single_sp::Guard<()>>>>);
    impl Drop for ReenterOnDrop {
        fn drop(&mut self) {
            if let Some(g) = self.0.borrow().as_ref() {
                g.sequence(|s| {
                    s.c(|(), _| ());
                });
            }
        }
    }

    let slot: Rc<RefCell<Option<single::single_sp::Guard<()>>>> = Rc::new(RefCell::new(None));
    let g = single::single_sp::guard(());
    let marker = ReenterOnDrop(slot.clone());
    g.sequence(|s| {
        s.a(move |(), _| drop(marker));
    });
    *slot.borrow_mut() = Some(g);

    // The replacement drops the old queue; the marker's `Drop` registers `c`,
    // replacing the `b` registration made by this call.
    slot.borrow()
        .as_ref()
        .expect("the guard is in the slot")
        .sequence(|s| {
            s.b(|(), _| ());
        });

    shadow_point::invoke!(single::single_sp, c(0));
    slot.borrow()
        .as_ref()
        .expect("the guard is in the slot")
        .verify();
    let g = slot.borrow_mut().take().expect("the guard is in the slot");
    drop(g);
}

/// The same drop-outside-the-borrow rule for `every`: the old registration's
/// captured destructor may re-enter `every`, and its registration wins.
#[test]
fn replaced_every_is_dropped_outside_the_borrow() {
    use std::cell::RefCell;
    use std::rc::Rc;

    struct ReenterOnDrop {
        slot: Rc<RefCell<Option<single::single_sp::Guard<()>>>>,
        hits: C,
    }
    impl Drop for ReenterOnDrop {
        fn drop(&mut self) {
            if let Some(g) = self.slot.borrow().as_ref() {
                let hits = self.hits.clone();
                g.every(|e| {
                    e.c(move |(), _| hits.inc());
                });
            }
        }
    }

    let hits = C::new();
    let slot: Rc<RefCell<Option<single::single_sp::Guard<()>>>> = Rc::new(RefCell::new(None));
    let g = single::single_sp::guard(());
    let marker = ReenterOnDrop {
        slot: slot.clone(),
        hits: hits.clone(),
    };
    g.every(|e| {
        e.a(move |(), _| {
            let _ = &marker;
        });
    });
    *slot.borrow_mut() = Some(g);

    // The replacement drops the old `Every`; the marker's `Drop` registers
    // `c`, replacing the `b` registration made by this call.
    slot.borrow()
        .as_ref()
        .expect("the guard is in the slot")
        .every(|e| {
            e.b(|(), _| ());
        });

    shadow_point::invoke!(single::single_sp, c(0));
    assert_eq!(
        hits.get(),
        1,
        "the every registration made from Drop must be the live one"
    );
    slot.borrow()
        .as_ref()
        .expect("the guard is in the slot")
        .verify();
    let g = slot.borrow_mut().take().expect("the guard is in the slot");
    drop(g);
}

/// The documented boundary: `fires`, `every`, and fire-once registration from
/// a predicate are not diagnosed.
#[test]
fn predicate_registrations_are_not_diagnosed() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let slot: Rc<RefCell<Option<single::single_sp::Guard<()>>>> = Rc::new(RefCell::new(None));
    let g = single::single_sp::guard(());
    let registered = slot.clone();
    g.sequence(move |s| {
        s.when(move |_: u32| {
            let slot = registered.borrow();
            let g = slot.as_ref().expect("the guard is in the slot");
            g.fires(single::single_sp::c, 1);
            g.every(|e| {
                e.b(|(), _| ());
            });
            g.c(|(), _| ());
            true
        })
        .a(|(), _| ());
    });
    *slot.borrow_mut() = Some(g);

    let r = std::panic::catch_unwind(|| shadow_point::invoke!(single::single_sp, a(0)));
    if r.is_err() {
        panic!(
            "predicate registrations must not be diagnosed: {}",
            panic_message(&r)
        );
    }
    shadow_point::invoke!(single::single_sp, c(0));
    shadow_point::invoke!(single::single_sp, b(0));
    let g = slot.borrow_mut().take().expect("the guard is in the slot");
    g.verify();
    drop(g);
}

/// The busy flag is per state: a predicate on A may invoke B, and a B callback
/// that re-enters A's queue gets A's diagnostic, not B's.
#[test]
fn predicate_can_invoke_another_state_that_reenters_the_first() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let (a, site) = guard_at_caller();
    let slot: Rc<RefCell<Option<single::single_sp::Guard<()>>>> = Rc::new(RefCell::new(None));
    let registered = slot.clone();
    a.sequence(move |s| {
        s.when(move |_: u32| {
            let b = first::first_sp::guard(());
            let b_slot = registered.clone();
            b.ping(move |(), _| {
                let slot = b_slot.borrow();
                let a = slot.as_ref().expect("A is in the slot");
                a.sequence(|_| {});
            });
            shadow_point::invoke!(first::first_sp, ping(0));
            true
        })
        .a(|(), _| ());
    });
    *slot.borrow_mut() = Some(a);

    let r = std::panic::catch_unwind(|| shadow_point::invoke!(single::single_sp, a(0)));
    let msg = panic_message(&r);
    assert!(msg.contains("shadow-point:"), "{msg}");
    assert!(msg.contains("inside a `when` predicate"), "{msg}");
    assert!(
        msg.contains(&format!("installed at {site}")),
        "want A's guard(...) site {site}: {msg}"
    );
    assert!(!msg.contains("BorrowMutError"), "{msg}");

    let a = slot.borrow_mut().take().expect("A is in the slot");
    a.sequence(|_| {});
    a.verify();
    drop(a);
}

/// The ordering-violation panic is raised after the sequence borrow is
/// released: a panic hook may re-enter the guard's `sequence` without a
/// `BorrowMutError`.
#[test]
fn ordering_violation_panic_hook_sees_no_borrow() {
    let _hook = panic_hook_guard();

    let g = single::single_sp::guard(());
    g.sequence(|s| {
        s.a(|(), _| {});
        s.b(|(), _| {});
    });
    hook_probe::put(g);

    let prev = std::panic::take_hook();
    hook_probe::install();
    let r = std::panic::catch_unwind(|| shadow_point::invoke!(single::single_sp, b(0)));
    std::panic::set_hook(prev);

    assert!(r.is_err(), "an out-of-order fire must panic");
    assert!(
        hook_probe::reentered(),
        "the hook must see the installed guard"
    );
    assert!(
        !hook_probe::failed(),
        "the hook reentered while the queue was borrowed"
    );

    let g = hook_probe::take();
    g.verify();
    drop(g);
}

/// A predicate panic runs the panic hook while `PredicateBusy` is still set.
/// The hook's reentry must be allowed and must not become a
/// panic-inside-a-panic abort.
#[test]
fn predicate_panic_with_reentering_hook_stays_alive() {
    let _hook = panic_hook_guard();

    let g = single::single_sp::guard(());
    g.sequence(|s| {
        s.when(|_: u32| -> bool { panic!("predicate boom") })
            .a(|(), _| ());
    });
    hook_probe::put(g);

    let prev = std::panic::take_hook();
    hook_probe::install();
    let r = std::panic::catch_unwind(|| shadow_point::invoke!(single::single_sp, a(0)));
    std::panic::set_hook(prev);

    assert!(r.is_err(), "the predicate panic must surface");
    assert_eq!(panic_message(&r), "predicate boom");
    assert!(
        hook_probe::reentered(),
        "the hook must see the installed guard while unwinding"
    );
    assert!(
        !hook_probe::failed(),
        "the hook reentered while the busy flag was set"
    );

    let g = hook_probe::take();
    g.verify();
    drop(g);
}

/// A caught predicate panic is safe: if a panic hook replaced the queue with a
/// different gated entry during the unwind, dispatch diagnoses the changed
/// head after releasing the borrow (only `Rc::ptr_eq` identifies it, the hook
/// name alone matches), and the hook may re-enter again without seeing the
/// queue borrowed.
#[test]
fn caught_predicate_panic_with_changed_head_panics_cleanly() {
    let _hook = panic_hook_guard();

    let (g, site) = guard_at_caller();
    g.sequence(|s| {
        s.when(|_: u32| -> bool {
            let _ = std::panic::catch_unwind(|| panic!("inner boom"));
            true
        })
        .a(|(), _| ());
    });
    hook_probe::put(g);

    let prev = std::panic::take_hook();
    hook_probe::install_with_replacement_head();
    let r = std::panic::catch_unwind(|| shadow_point::invoke!(single::single_sp, a(0)));
    std::panic::set_hook(prev);

    let msg = panic_message(&r);
    assert!(msg.contains("shadow-point:"), "{msg}");
    assert!(
        msg.contains("had its sequence changed under a `when` predicate"),
        "{msg}"
    );
    assert!(
        msg.contains(&format!("installed at {site}")),
        "want the guard(...) site {site}: {msg}"
    );
    assert!(!msg.contains("BorrowMutError"), "{msg}");
    assert!(
        hook_probe::reentered(),
        "the hook must have replaced the queue"
    );
    assert!(
        !hook_probe::failed(),
        "the hook reentered while the queue was borrowed"
    );
    assert_eq!(
        hook_probe::wrong_steps(),
        0,
        "the replacement step ran: the check matched the hook name, not the identity"
    );

    let g = hook_probe::take();
    g.verify();
    drop(g);
}
