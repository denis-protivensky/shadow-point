#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
// The crate dogfoods the lint its consumers are subject to. `define_sp!`
// emits public items (guard, hook enum/constants, hook methods, builders), and
// a consumer that keeps `#![deny(missing_docs)]` fails its
// *test* build on any of them that carries no doc comment — production
// builds are clean because the caller gates the macro with `#[cfg(test)]`,
// so only a test build sees the generated items. `missing_docs` is inert
// outside a library crate and for `#[doc(hidden)]` items, so the pin lives
// here, in the test build of this crate, on the `sp_docs` probe module.
#![deny(missing_docs)]

// --- invoke! macro ---

/// Fire a hook on the current thread with `invoke!(module_path, hook(args))`.
///
/// Pass the declared hook arguments. Dispatch supplies the guarded `&T`
/// to the registered closures.
///
/// The macro is a block expression that returns `()`. In a build with
/// `cfg(test)`, it evaluates the arguments even when the current thread has
/// no guard. Outside `cfg(test)`, the block is empty and the arguments are
/// never evaluated. `cfg(test)` is per crate: a `tests/` integration test
/// compiles its own crate with it, but the library it calls is built without
/// it, so the library's `#[cfg(test)]` hooks are absent and its `invoke!`
/// sites compile to empty blocks.
///
/// # Dev-dependency seam
///
/// To keep `shadow-point` out of production dependencies, put it under
/// `[dev-dependencies]` and add `#[cfg(test)]` to the `define_sp!`
/// declaration and each direct `invoke!` call. The compiler resolves the
/// macro path before expanding it, so an ungated call fails to resolve
/// the dev-dependency in a production build.
///
/// For many call sites, a local macro can carry the attribute:
///
/// ```rust,no_run
/// // src/seam.rs — plain macro_rules; nothing here depends on the crate
/// macro_rules! sp_invoke {
///     ($($t:tt)*) => {
///         #[cfg(test)]
///         ::shadow_point::invoke!($($t)*);
///     };
/// }
/// ```
///
/// ```text
/// // src/lib.rs — textual macro scope: the seam module must precede every
/// // module that calls sp_invoke!; an explicit `use` per module works too
/// #[macro_use]
/// mod seam;
/// ```
///
/// Call it as `sp_invoke!(map_sp, before_insert(&key));`. Check both builds
/// with `cargo build` and `cargo test`.
///
/// # Fault injection
///
/// A hook can set a test-only flag that the instrumented function checks.
/// For repeated use, declare `inject: &Cell<bool>` as the last hook argument
/// and let a local macro manage the flag:
///
/// ```rust,no_run
/// struct Full;
///
/// fn alloc(capacity: usize) -> Result<(), Full> {
///     macro_rules! sp_inject {
///         ($sp:path, $hook:ident($($arg:expr),* $(,)?), $body:block) => {
///             #[cfg(test)]
///             {
///                 let __sp_inject = ::core::cell::Cell::new(false);
///                 ::shadow_point::invoke!($sp, $hook($($arg,)* &__sp_inject));
///                 if __sp_inject.get() {
///                     let _: () = $body; // rejects a value block; write `return`
///                 }
///             }
///         };
///     }
///
///     sp_inject!(map_sp, before_alloc_node(capacity), { return Err(Full); });
///     Ok(())
/// }
/// ```
///
/// # Threads and async
///
/// Each firing thread needs its own guard. A thread without a guard runs
/// no hook closures. Async tasks on the same thread share its install, and
/// a task that resumes on a different thread uses that thread's install.
/// With Tokio, you can run the instrumented code in `spawn_blocking` and
/// install the guard inside that closure. The `tokio-async` feature provides
/// `TokioAsyncGate` for observing fires from the async test body.
#[macro_export]
macro_rules! invoke {
    ($module:path, $func:ident ( $($args:expr),* $(,)? )) => {
        {
            #[cfg(test)]
            {
                use $module as __sp;
                __sp::with_dyn(|__sp| __sp.$func($($args),*));
            }
        }
    };
}

// --- trace_enabled ---
/// Return whether hook tracing is enabled.
///
/// Checks for `SP_TRACE` once per process on the first call. Any value,
/// including `0`, enables tracing. Each dispatched fire prints its hook
/// name, the same zero-based index as [`current_fire`], and the thread
/// name to stderr.
pub fn trace_enabled() -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    // The environment is process-global, so the answer is computed once and
    // cached.
    static ON: AtomicBool = AtomicBool::new(false);
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| ON.store(std::env::var_os("SP_TRACE").is_some(), Ordering::Relaxed));
    ON.load(Ordering::Relaxed)
}

// --- Gate ---

/// A shared flag for coordinating threads in a test.
///
/// [`set`](Self::set) raises the flag and wakes waiting threads. Later waits
/// return immediately while the flag stays set. If you call
/// [`clear`](Self::clear) before a woken waiter checks the flag, that waiter
/// can miss the signal. Before reusing a gate, make sure the previous waiters
/// have observed it. A poisoned lock, such as a panicking waiter, is
/// recovered.
///
/// # Where to set and wait
///
/// Call `set()` from a hook to signal that execution reached that point.
/// Call it after the instrumented function returns if the next worker needs
/// that function to finish and release its locks.
///
/// Wait in the worker body. To deliberately pause inside a hook, use
/// [`must_wait`](Self::must_wait) with a timeout and make sure the thread
/// that sets the gate can proceed while the hook holds any locks. Choose a
/// budget that allows for scheduling delays on a busy machine. Gate waits
/// block the OS thread, so keep them off the async executor.
#[derive(Debug, Default)]
pub struct Gate {
    flag: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
}

impl Gate {
    /// Create a new, unset gate.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, bool> {
        self.flag
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Set the flag and wake all waiting threads.
    pub fn set(&self) {
        let mut flag = self.lock();
        *flag = true;
        self.cv.notify_all();
    }

    /// Clear the flag so subsequent waits need another [`set`](Self::set).
    pub fn clear(&self) {
        *self.lock() = false;
    }

    /// Whether the gate is currently set.
    #[must_use]
    pub fn is_set(&self) -> bool {
        *self.lock()
    }

    /// Block until the flag is set, potentially forever. Use
    /// [`must_wait`](Self::must_wait) to fail the test after a timeout.
    pub fn wait(&self) {
        let flag = self.lock();
        drop(
            self.cv
                .wait_while(flag, |set| !*set)
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }

    /// Wait up to `timeout` for the flag and return whether it was observed set.
    ///
    /// A zero duration checks the flag without waiting for a signal. The
    /// budget starts after acquiring the flag lock, and the wait must
    /// reacquire it before returning.
    pub fn wait_timeout(&self, timeout: std::time::Duration) -> bool {
        let flag = self.lock();
        let (flag, _) = self
            .cv
            .wait_timeout_while(flag, timeout, |set| !*set)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *flag
    }

    /// Like [`wait_timeout`](Self::wait_timeout), but panics on timeout.
    ///
    /// # Panics
    ///
    /// Panics if the flag is still unset when the wait times out.
    pub fn must_wait(&self, timeout: std::time::Duration) {
        assert!(
            self.wait_timeout(timeout),
            "shadow-point: gate wait timed out after {timeout:?}"
        );
    }
}

// --- TokioAsyncGate (feature = "tokio-async") ---

/// A counter an async test can wait on without blocking the executor thread.
///
/// Call [`fire`](Self::fire) from a hook and await
/// [`wait_at_least(n)`](Self::wait_at_least) in the test body. The count is
/// shared across clones and each call to `fire()` adds one.
///
/// The gate can cross threads. Guards stay on their installing thread, so
/// tasks on the same thread share its install, including on Tokio's
/// `current_thread` runtime. With `spawn_blocking`, install the guard in
/// the blocking worker and pass it a clone of the gate.
///
/// Available with the `tokio-async` feature.
#[cfg(feature = "tokio-async")]
#[derive(Clone, Debug, Default)]
pub struct TokioAsyncGate(std::sync::Arc<Inner>);

#[cfg(feature = "tokio-async")]
#[derive(Default, Debug)]
struct Inner {
    count: std::sync::atomic::AtomicUsize,
    woke: tokio::sync::Notify,
}

#[cfg(feature = "tokio-async")]
impl TokioAsyncGate {
    /// Create a new gate at count zero.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Increment the count and wake all registered waiters. The count wraps
    /// on `usize` overflow.
    pub fn fire(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        self.0.count.fetch_add(1, SeqCst);
        self.0.woke.notify_waiters();
    }

    /// Current fire count.
    #[must_use]
    pub fn count(&self) -> usize {
        use std::sync::atomic::Ordering::SeqCst;
        self.0.count.load(SeqCst)
    }

    /// Wait until [`count()`](Self::count) reaches or exceeds `n`.
    ///
    /// Returns immediately if the count is already high enough. The wait
    /// has no timeout and stays pending if the count never reaches `n`.
    pub async fn wait_at_least(&self, n: usize) {
        loop {
            let w = self.0.woke.notified();
            tokio::pin!(w);
            // Register before checking the count so a concurrent fire cannot
            // land between the check and registration and miss this waiter.
            w.as_mut().enable();
            if self.count() >= n {
                return;
            }
            w.await;
        }
    }
}

// --- Fire info ---

/// The hook name and fire index returned by [`current_fire`].
#[derive(Clone, Copy, Debug)]
pub struct FireInfo {
    /// Name of the hook being dispatched.
    pub hook: &'static str,
    /// Zero-based fire index, counted separately for each hook on each guard.
    pub index: usize,
}

// `const {}` would be the idiomatic modern form, but inline const blocks
// are experimental until 1.79 and the crate targets MSRV 1.61.
thread_local! {
    #[allow(clippy::missing_const_for_thread_local)]
    static CURRENT_FIRE: std::cell::Cell<Option<FireInfo>> =
        std::cell::Cell::new(None);
}

/// Return the current hook's [`FireInfo`] on this thread.
///
/// Available in `every` and one-shot closures, sequence steps, and `when`
/// predicates. Returns `None` outside dispatch.
#[must_use]
pub fn current_fire() -> Option<FireInfo> {
    CURRENT_FIRE.with(std::cell::Cell::get)
}

/// RAII guard that installs [`FireInfo`] as the current fire on this thread
/// and restores the previous value on drop (panic-safe and nesting-safe).
/// Hidden: used only from macro expansions generated by [`define_sp!`].
#[doc(hidden)]
#[must_use]
pub struct CurrentFire {
    prev: Option<FireInfo>,
}

impl CurrentFire {
    #[doc(hidden)]
    pub fn install(info: FireInfo) -> Self {
        let prev = CURRENT_FIRE.with(|c| c.replace(Some(info)));
        Self { prev }
    }
}

impl Drop for CurrentFire {
    fn drop(&mut self) {
        CURRENT_FIRE.with(|c| c.set(self.prev.take()));
    }
}

// See CURRENT_FIRE: inline `const {}` blocks are experimental until 1.79.
thread_local! {
    // Addresses of `State<T>` instances currently dispatching a hook on this
    // thread. Per-thread: a genuinely concurrent fire from another thread is
    // never suppressed, and `contains` still gives per-install (guard)
    // re-entry suppression that survives transitive nesting (A -> B -> A).
    #[allow(clippy::missing_const_for_thread_local)]
    static EXEC_STACK: std::cell::RefCell<Vec<*const ()>> =
        std::cell::RefCell::new(Vec::new());
}

/// RAII guard that marks a sync point as executing on this thread for the
/// duration of a hook dispatch (panic-safe). Hidden: used only from macro
/// expansions generated by [`define_sp!`].
///
/// Re-entry suppression is per-thread and per installed guard: a dispatch
/// of any hook of the currently dispatching guard from the same thread is
/// suppressed, while a new guard of the same module (its own state) and a
/// genuinely concurrent fire from another thread both proceed.
#[doc(hidden)]
#[must_use]
pub struct ExecSink(*const ());

impl ExecSink {
    #[doc(hidden)]
    #[must_use]
    pub fn try_enter(sp: *const ()) -> Option<Self> {
        EXEC_STACK.with(|s| {
            let mut stack = s.borrow_mut();
            if stack.contains(&sp) {
                None
            } else {
                stack.push(sp);
                Some(Self(sp))
            }
        })
    }
}

impl Drop for ExecSink {
    fn drop(&mut self) {
        EXEC_STACK.with(|s| {
            let popped = s.borrow_mut().pop();
            // Dispatches on one thread are strictly nested (RAII), so the
            // top of the stack must be this dispatch's own entry.
            debug_assert_eq!(popped, Some(self.0), "ExecSink stack discipline violated");
        });
    }
}

/// The phase-1 result of inspecting the sequence head. Hidden: used only from
/// macro expansions generated by [`define_sp!`].
#[doc(hidden)]
pub enum SequenceHead<P> {
    /// No head match: the fire falls through to fire-once.
    Fallthrough,
    /// A plain head entry: pop it.
    Consume,
    /// A predicate-gated head entry: evaluate the predicate outside the
    /// borrow, then pop it on `true`.
    Gated(P),
    /// A later entry matches the fired hook while an earlier one is pending:
    /// the expected and fired names, panicked from phase 2 after the borrow is
    /// released.
    Violation(&'static str, &'static str),
}

/// Sets the predicate-busy flag for the duration of the call and clears it on
/// normal return and on unwind. Hidden: used only from macro expansions
/// generated by [`define_sp!`].
#[doc(hidden)]
#[must_use]
pub struct PredicateBusy<'a>(&'a std::cell::Cell<bool>);

impl<'a> PredicateBusy<'a> {
    #[doc(hidden)]
    pub fn enter(flag: &'a std::cell::Cell<bool>) -> Self {
        flag.set(true);
        Self(flag)
    }
}

impl Drop for PredicateBusy<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Raised by the generated `borrow_sequence` when a `when` predicate
/// re-enters the queue. Hidden: used only from macro expansions generated by
/// [`define_sp!`].
#[doc(hidden)]
#[cold]
pub fn predicate_reentry_panic(site: &'static std::panic::Location<'static>) -> ! {
    panic!(
        "shadow-point: the guard installed at {} is inside a \
         `when` predicate: calling `sequence`/`verify` from it \
         is not allowed; predicates must be pure checks",
        site,
    );
}

/// Raised by the generated dispatch when a caught panic inside a `when`
/// predicate let a panic hook replace the sequence head. Hidden: used only
/// from macro expansions generated by [`define_sp!`].
#[doc(hidden)]
#[cold]
pub fn sequence_changed_panic(site: &'static std::panic::Location<'static>) -> ! {
    panic!(
        "shadow-point: the guard installed at {} had its sequence changed under \
         a `when` predicate; the gated step is no longer at the head",
        site,
    );
}

// --- define_sp! macro ---

/// Generate a module containing a set of hooks.
///
/// The module provides `guard(value)` to install a `Guard<T>` on the
/// current thread. Each declared hook gets a registration method on the
/// guard and a constant of type `Hook` for count assertions. Use distinct
/// module names to declare several sets of hooks in the same file.
///
/// # Example
///
/// This snippet shows a hook declaration, registration, and call site.
/// Dispatch is disabled in doctests. Run the full register example with
/// `cargo test --example register_private` in this crate's repository.
///
/// ```rust,no_run
/// shadow_point::define_sp! {
///     mod register_sp {
///         before_store(value: u32),
///     }
/// }
///
/// let g = register_sp::guard(());
/// g.before_store(|_, value| assert_eq!(value, 7));
/// shadow_point::invoke!(register_sp, before_store(7));
/// ```
///
/// # Registration
///
/// - `g.a(f)` registers a one-shot closure and expects one fire by default.
///   Use `g.a(f).fires(n)` to change the expected count.
/// - `g.sequence(|s| { s.a(f).b(h); })` requires both steps in order.
///   Use `s.when(pred).a(f)` for a conditional step within the sequence.
/// - `g.every(|e| { e.a(f); })` registers a closure for every fire of `a`.
/// - `g.fires(my_sp::a, n)` asserts the count without registering a closure.
///
/// On each fire, the guard increments the hook's count and runs its
/// `every` closure first. Then it checks the sequence:
///
/// - If the first step matches the hook, that step runs. For a `when` step,
///   the predicate must return `true`; otherwise the step stays pending.
/// - If the hook matches a later step but not the first, dispatch panics.
/// - If no pending step matches, the one-shot closure can run, but only
///   on the hook's first fire. A matching first step takes precedence
///   even if its predicate returns `false`. The one-shot closure then
///   cannot run on later fires.
///
/// A hook called from within a callback on the same guard is suppressed
/// before counting. Each `sequence` or `every` call replaces its previous
/// registration. Both `fires` forms return `&Guard` for chaining.
///
/// # Callbacks
///
/// The guarded value, hook closures, and predicates must be `'static`.
/// They can hold owned `!Send` values such as an `Rc`. One-shot and sequence
/// closures use `FnOnce(&T, args…)`, and `every` uses `Fn(&T, args…)`.
///
/// A `when` predicate takes the hook arguments (`Fn(args…) -> bool`).
/// Keep it free of side effects. It runs only when the matching step is
/// first in the queue. Calling `sequence` or `verify` on the same guard
/// from the predicate panics; other registrations from it are allowed but
/// not checked.
///
/// Callbacks run inside the instrumented function, which may still hold
/// locks. Record events and signal other threads from callbacks. See
/// [`Gate`] for where to wait.
///
/// # Reserved hook names
///
/// The names `sequence`, `every`, `fires`, `verify`, `guard`, `with_dyn`,
/// and `when` are reserved. This also applies to their raw forms, such as
/// `r#sequence`.
///
/// # Hook arguments
///
/// Hook arguments must be `Copy`. Use a shared reference, such as
/// `key: &K`, to pass a non-`Copy` value without moving it. Hook callbacks
/// receive the guarded reference `&T` followed by the declared arguments.
///
/// # Threads
///
/// Install a guard in each worker whose fires you want to observe. Counts
/// and sequences are per guard. Use [`Gate`] to order actions across
/// threads. A guard is `!Send` and must stay on the thread that created it.
///
/// ```compile_fail
/// shadow_point::define_sp! {
///     mod send_probe { ping(v: u32), }
/// }
/// let g = send_probe::guard(0u32);
/// std::thread::spawn(move || {
///     drop(g); // ERROR: `Guard<u32>` cannot be sent between threads
/// });
/// ```
#[macro_export]
macro_rules! define_sp {
    (
        $vis:vis mod $name:ident
        {
            $( $method:ident ( $( $arg:ident : $arg_ty:ty ),* $(,)? ) ),+ $(,)?
        }
    ) => {
        #[doc = concat!(
            "Hooks for `", stringify!($name), "`. Call `guard(value)` to install \
             them on the current thread. See `Guard` for registration and \
             use the hook constants to assert counts."
        )]
        #[allow(non_camel_case_types, non_upper_case_globals, dead_code)]
        $vis mod $name {
            // ── Reserved hook names (the fixed public surface) ───────
            //
            // A local macro (not exported): reject hook names that collide with
            // the fixed public surface — the registration methods
            // (sequence/every/fires/verify), the module constructor (guard),
            // the dispatch fn (with_dyn), and the gated-step constructor
            // (when). All fixed machinery lives in a private submodule, with
            // the generated per-hook fields and functions kept apart from its
            // own fields and functions, so no other identifier can collide
            // (D26; 7 arms).
            const _: () = {
                macro_rules! __sp_reject {
                    (@reject $n:literal, $w:literal) => {
                        ::core::compile_error!(::core::concat!(
                            "`", $n, "` is a reserved hook name: ", $w
                        ));
                    };
                    (sequence) => { __sp_reject!(@reject "sequence",
                        "it collides with the generated registration method `sequence`"); };
                    (every) => { __sp_reject!(@reject "every",
                        "it collides with the generated registration method `every`"); };
                    (fires) => { __sp_reject!(@reject "fires",
                        "it collides with the generated `fires` method and hook constant"); };
                    (verify) => { __sp_reject!(@reject "verify",
                        "it collides with the generated `verify` method"); };
                    (guard) => { __sp_reject!(@reject "guard",
                        "it collides with the module constructor `guard` in the value namespace"); };
                    (with_dyn) => { __sp_reject!(@reject "with_dyn",
                        "it collides with the module dispatch fn `with_dyn` in the value namespace"); };
                    (when) => { __sp_reject!(@reject "when",
                        "it collides with the gated-step constructor `Seq::when`"); };
                    // A raw identifier names the same item to rustc; route it
                    // to the plain arm so it gets the same diagnostic.
                    (r#sequence) => { __sp_reject!(sequence); };
                    (r#every) => { __sp_reject!(every); };
                    (r#fires) => { __sp_reject!(fires); };
                    (r#verify) => { __sp_reject!(verify); };
                    (r#guard) => { __sp_reject!(guard); };
                    (r#with_dyn) => { __sp_reject!(with_dyn); };
                    (r#when) => { __sp_reject!(when); };
                    ($other:ident) => {};
                }
                $( __sp_reject!($method); )+
            };

            // ── Hook identifiers ─────────────────────────────────────

            /// Hook identifiers for `Guard::fires`. Each declared hook has
            /// a corresponding constant in this module.
            #[repr(usize)]
            #[derive(Debug, Clone, Copy, PartialEq, Eq)]
            #[allow(non_camel_case_types)]
            pub enum Hook {
                $(
                    #[doc = concat!("The `", stringify!($method), "` hook.")]
                    $method,
                )+
            }

            $(
                #[doc = concat!("The `", stringify!($method), "` hook identifier for `fires`.")]
                #[allow(non_upper_case_globals)]
                pub const $method: Hook = Hook::$method;
            )+

            // ── Fixed machinery (private submodule) ──────────────────
            //
            // Everything with a fixed name lives here, so a hook name can
            // never collide with it in the value or method namespace. The
            // per-hook operations are free functions; dispatch lives on
            // Owner, which receives no generated hook methods at this scope.

            #[doc(hidden)]
            #[allow(dead_code, non_camel_case_types, non_snake_case)]
            mod __sp_impl {
                use super::Hook;

                /// Hook names indexed by discriminant, for diagnostics. A
                /// free item in the private submodule, so a hook named
                /// `__SP_NAMES` cannot shadow it (and the name is not reserved).
                const __SP_NAMES: &[&str] = &[$(stringify!($method)),+];

                /// The hook's own name, for diagnostics.
                fn __sp_name(h: Hook) -> &'static str {
                    __SP_NAMES[h as usize]
                }

                // Dispatch trait: erases the guarded value type so one
                // thread-local slot serves any `T`.
                pub trait Hooks {
                    $(
                        fn $method(&self $( , _: $arg_ty)*) {
                            // D29: reject non-Copy hook arguments at the
                            // declaration. A nested fn per argument gives
                            // each its own scope; the const item's E0277
                            // spans the declared type token.
                            $(
                                fn $arg() {
                                    fn needs_copy<T: Copy>() {}
                                    const _CHECK: fn() = needs_copy::<$arg_ty>;
                                }
                            )*
                        }
                    )+
                }

                struct Default;
                impl Hooks for Default {}
                static DEFAULT: Default = Default;

                thread_local! {
                    static TL: ::std::cell::RefCell<
                        Option<::std::rc::Rc<dyn Hooks>>
                    > = ::std::cell::RefCell::new(None);
                }

                /// Dispatch a closure with the sync point installed on this
                /// thread. Used by `invoke!`.
                #[inline]
                pub fn with_dyn<R>(
                    f: impl ::std::ops::FnOnce(&dyn Hooks) -> R,
                ) -> R {
                    // Clone out and release the borrow BEFORE the call: a
                    // hook that installs/drops a guard takes this same slot
                    // mutably, and the clone keeps the state alive for the
                    // whole fire.
                    let held = TL.with(|c| c.borrow().clone());
                    match held {
                        Some(sp) => f(&*sp),
                        None => f(&DEFAULT),
                    }
                }

                // ── Sequence entries ─────────────────────────────────

                pub enum SeqAction<T: 'static> {
                    $( $method(
                        Option<::std::rc::Rc<dyn Fn($($arg_ty),*) -> bool>>,
                        Box<dyn FnOnce(&T $( , $arg_ty)*)>,
                    ), )+
                }

                impl<T: 'static> SeqAction<T> {
                    fn hook(&self) -> Hook {
                        match self {
                            $( Self::$method(..) => Hook::$method, )+
                        }
                    }
                    fn matches(&self, h: Hook) -> bool {
                        self.hook() == h
                    }
                    fn name(&self) -> &'static str {
                        __sp_name(self.hook())
                    }
                }

                // ── Every-fire closures ──────────────────────────────

                /// The `every` registration builder.
                pub struct Every<T: 'static> {
                    $( $method: Option<
                        ::std::rc::Rc<dyn Fn(&T $( , $arg_ty)*)>
                    >, )+
                }

                impl<T: 'static> Every<T> {
                    $(
                        /// Register a closure that runs on every fire of this hook.
                        #[allow(clippy::type_complexity)]
                        pub fn $method(
                            &mut self,
                            f: impl Fn(&T $( , $arg_ty)*) + 'static,
                        ) -> &mut Self {
                            self.$method = Some(::std::rc::Rc::new(f));
                            self
                        }
                    )+
                }

                // ── Sequence builder ─────────────────────────────────

                /// The `sequence` registration builder.
                pub struct Seq<T: 'static> {
                    seq: ::std::collections::VecDeque<SeqAction<T>>,
                }

                impl<T: 'static> Seq<T> {
                    $(
                        /// Push a sequence entry for this hook.
                        pub fn $method(
                            &mut self,
                            f: impl FnOnce(&T $( , $arg_ty)*) + 'static,
                        ) -> &mut Self {
                            self.seq.push_back(SeqAction::$method(None, Box::new(f)));
                            self
                        }
                    )+

                    /// Start a predicate-gated step: `s.when(pred).<hook>(f)`.
                    /// The predicate runs on matching fires while this step
                    /// is first in the queue. The step runs once, when the
                    /// predicate returns `true`.
                    pub fn when<P>(&mut self, pred: P) -> When<'_, T, P> {
                        When { seq: self, pred }
                    }
                }

                /// The gated-step sub-builder returned by `Seq::when`.
                pub struct When<'a, T: 'static, P> {
                    seq: &'a mut Seq<T>,
                    pred: P,
                }

                impl<'a, T: 'static, P> When<'a, T, P> {
                    $(
                        /// Add a step that runs when this hook's arguments
                        /// satisfy the predicate.
                        pub fn $method(
                            self,
                            f: impl FnOnce(&T $( , $arg_ty)*) + 'static,
                        ) -> &'a mut Seq<T>
                        where
                            P: Fn($($arg_ty),*) -> bool + 'static,
                        {
                            self.seq.seq.push_back(
                                SeqAction::$method(
                                    Some(::std::rc::Rc::new(self.pred)),
                                    Box::new(f),
                                ),
                            );
                            self.seq
                        }
                    )+
                }

                // ── State ────────────────────────────────────────────

                // Fixed fields and generated per-hook fields live in two
                // structs wrapped by a tuple: no named field is shared
                // between the fixed machinery and a hook's own field name,
                // so every identifier is legal as a hook name (D26).
                struct StateFixed<T: 'static> {
                    __sp_value: T,
                    __sp_every: ::std::cell::RefCell<Every<T>>,
                    __sp_sequence: ::std::cell::RefCell<
                        ::std::collections::VecDeque<SeqAction<T>>
                    >,
                    __sp_installed_at: &'static std::panic::Location<'static>,
                    __sp_calls: ::std::vec::Vec<::std::cell::Cell<usize>>,
                    __sp_expected: ::std::vec::Vec<::std::cell::Cell<Option<usize>>>,
                    __sp_reported: ::std::cell::Cell<bool>,
                    __sp_predicate_busy: ::std::cell::Cell<bool>,
                }

                struct StateRegs<T: 'static> {
                    $(
                        $method: ::std::cell::Cell<
                            Option<Box<dyn FnOnce(&T $( , $arg_ty)*)>>
                        >,
                    )+
                }

                struct State<T: 'static>(StateFixed<T>, StateRegs<T>);

                fn new_state<T: 'static>(
                    value: T,
                    installed_at: &'static std::panic::Location<'static>,
                ) -> State<T> {
                    let n = __SP_NAMES.len();
                    State(
                        StateFixed {
                            __sp_value: value,
                            __sp_every: ::std::cell::RefCell::new(Every {
                                $( $method: None, )+
                            }),
                            __sp_sequence: ::std::cell::RefCell::new(
                                ::std::collections::VecDeque::new()
                            ),
                            __sp_installed_at: installed_at,
                            __sp_calls: ::std::vec![::std::cell::Cell::new(0); n],
                            __sp_expected: ::std::vec![::std::cell::Cell::new(None); n],
                            __sp_reported: ::std::cell::Cell::new(false),
                            __sp_predicate_busy: ::std::cell::Cell::new(false),
                        },
                        StateRegs { $( $method: ::std::cell::Cell::new(None), )+ },
                    )
                }

                // Generated per-hook functions live in their own module: a
                // hook name can then shadow any fixed item imported from the
                // parent, but never collide with one.
                mod __sp_hooks {
                    use super::*;

                    $(
                        pub(super) fn $method<T: 'static>(
                            st: &State<T>,
                            f: impl FnOnce(&T $( , $arg_ty)*) + 'static,
                        ) {
                            st.1.$method.set(Some(Box::new(f)));
                            super::set_expected_if_unset(st, Hook::$method, 1);
                        }
                    )+
                }

                // ── Per-hook operations (free functions) ─────────────

                fn bump_call<T: 'static>(
                    st: &State<T>, h: Hook,
                ) -> usize {
                    let cell = &st.0.__sp_calls[h as usize];
                    let previous = cell.get();
                    cell.set(previous.wrapping_add(1));
                    previous
                }

                fn set_expected<T: 'static>(
                    st: &State<T>, h: Hook, n: usize,
                ) {
                    st.0.__sp_expected[h as usize].set(Some(n));
                }

                fn set_expected_if_unset<T: 'static>(
                    st: &State<T>, h: Hook, n: usize,
                ) {
                    let slot = &st.0.__sp_expected[h as usize];
                    if slot.get().is_none() {
                        slot.set(Some(n));
                    }
                }

                /// The single access point to the sequence queue.
                ///
                /// Every read and write goes through here. A predicate runs
                /// outside the borrow, so `borrow_mut` alone would let it
                /// re-register the sequence mid-dispatch: the gated head in
                /// flight would then pop a different entry. The busy flag is
                /// what keeps the queue fixed while that head is in flight; it
                /// also makes the panic name the install site and the rule
                /// instead of surfacing a bare `BorrowMutError`. The plain
                /// `borrow_mut` is an internal invariant: no user callback or
                /// destructor runs while the queue is borrowed. The check is
                /// skipped while unwinding: a panic hook runs before
                /// `PredicateBusy` clears the flag and must not panic, and the
                /// dispatch never pops the head during an unwind.
                fn borrow_sequence<T: 'static>(
                    st: &State<T>,
                ) -> ::std::cell::RefMut<
                    '_,
                    ::std::collections::VecDeque<SeqAction<T>>,
                > {
                    if st.0.__sp_predicate_busy.get() && !std::thread::panicking() {
                        $crate::predicate_reentry_panic(st.0.__sp_installed_at);
                    }
                    st.0.__sp_sequence.borrow_mut()
                }

                fn build_sequence<T: 'static>(
                    st: &State<T>, f: impl FnOnce(&mut Seq<T>),
                ) {
                    let mut builder = Seq {
                        seq: ::std::collections::VecDeque::new(),
                    };
                    f(&mut builder);
                    // Replace under the borrow; destroy the old queue only
                    // after it is released — its closures may capture values
                    // whose `Drop` re-enters `sequence`.
                    let replaced = {
                        let mut seq = borrow_sequence(st);
                        ::std::mem::replace(&mut *seq, builder.seq)
                    };
                    drop(replaced);
                }

                fn set_every<T: 'static>(
                    st: &State<T>, f: impl FnOnce(&mut Every<T>),
                ) {
                    let mut every = Every { $( $method: None, )+ };
                    f(&mut every);
                    // Same rule as `build_sequence`: `replace` hands the old
                    // registration back for destruction after the borrow.
                    drop(st.0.__sp_every.replace(every));
                }

                fn report_while_unwinding(message: &str) {
                    use ::std::io::Write;
                    let _ = writeln!(
                        std::io::stderr(),
                        "shadow-point: {message} (while unwinding)"
                    );
                }

                /// Mark the state reported, then raise `panic` (or print it
                /// while unwinding). Shared by both `assert_fires` paths; the
                /// caller supplies the panic form so the count path keeps its
                /// `assert_eq!` payload shape.
                fn report_mismatch<T: 'static>(
                    st: &State<T>,
                    unwinding: bool,
                    message: &str,
                    raise: impl FnOnce(),
                ) {
                    st.0.__sp_reported.set(true);
                    if unwinding {
                        report_while_unwinding(message);
                    } else {
                        raise();
                    }
                }

                #[track_caller]
                fn assert_fires<T: 'static>(
                    st: &State<T>, from_drop: bool,
                ) {
                    if from_drop && st.0.__sp_reported.get() {
                        return;
                    }
                    let unwinding = std::thread::panicking();
                    let trail = {
                        let seq = borrow_sequence(st);
                        if seq.is_empty() {
                            None
                        } else {
                            Some(format!(
                                "sync point sequence not fully consumed: \
                                 {} entr{} remaining [{}] (installed at {})",
                                seq.len(),
                                if seq.len() == 1 { "y" } else { "ies" },
                                seq.iter()
                                    .map(|e| e.name())
                                    .collect::<Vec<_>>()
                                    .join(", "),
                                st.0.__sp_installed_at,
                            ))
                        }
                    };
                    if let Some(message) = trail {
                        report_mismatch(st, unwinding, &message, || panic!("{message}"));
                    }
                    for (i, expected) in st.0.__sp_expected.iter().enumerate() {
                        let expected = match expected.get() {
                            Some(expected) => expected,
                            None => continue,
                        };
                        let actual = st.0.__sp_calls[i].get();
                        if actual == expected {
                            continue;
                        }
                        let message = format!(
                            "sync point hook `{}` fired {actual} \
                             time(s), expected {expected} (installed at {})",
                            __SP_NAMES[i],
                            st.0.__sp_installed_at,
                        );
                        report_mismatch(st, unwinding, &message, || {
                            assert_eq!(actual, expected, "{message}");
                        });
                    }
                }

                // ── Owner: the single assertion/reclamation point ────

                struct Owner<T: 'static> {
                    state: Option<State<T>>,
                }

                fn new_owner<T: 'static>(state: State<T>) -> Owner<T> {
                    Owner { state: Some(state) }
                }

                fn owner_state<T: 'static>(owner: &Owner<T>) -> &State<T> {
                    owner.state
                        .as_ref()
                        .expect("shadow-point: owner used after drop")
                }

                impl<T: 'static> Hooks for Owner<T> {
                    $(
                        fn $method(&self $( , $arg: $arg_ty)*) {
                            let st = owner_state(self);
                            let addr = st as *const State<T> as *const ();
                            let _e = match $crate::ExecSink::try_enter(addr) {
                                Some(entered) => entered,
                                None => return,
                            };
                            let h = Hook::$method;
                            let idx = bump_call(st, h);
                            if $crate::trace_enabled() {
                                eprintln!(
                                    "[sp] {} call #{} thread={}",
                                    __sp_name(h),
                                    idx,
                                    std::thread::current()
                                        .name()
                                        .unwrap_or("<unnamed>"),
                                );
                            }
                            let _f = $crate::CurrentFire::install($crate::FireInfo {
                                hook: __sp_name(h),
                                index: idx,
                            });
                            let every = st.0.__sp_every.borrow().$method.clone();
                            if let Some(f) = every {
                                f(&st.0.__sp_value $( , $arg)*);
                            }
                            // Phase 1: inspect the head under a short borrow.
                            // A gated head only clones its predicate out
                            // here. An ordering violation carries the two
                            // names out and panics from phase 2, after the
                            // release, so even a user panic hook never sees
                            // the queue borrowed.
                            let head: $crate::SequenceHead<_> = {
                                let seq = borrow_sequence(st);
                                match seq.front() {
                                    None => $crate::SequenceHead::Fallthrough,
                                    Some(front) if front.matches(h) => match front {
                                        SeqAction::$method(Some(pred), _) => {
                                            $crate::SequenceHead::Gated(::std::rc::Rc::clone(pred))
                                        }
                                        SeqAction::$method(None, _) => $crate::SequenceHead::Consume,
                                        // front.matches(h) guarantees this variant.
                                        _ => unreachable!(
                                            "shadow-point: sequence head matched a \
                                             different hook variant"
                                        ),
                                    },
                                    Some(front) => {
                                        if seq.iter().any(|e| e.matches(h)) {
                                            // A guard owns its own sequence,
                                            // so an out-of-order fire is a
                                            // one-thread ordering violation —
                                            // panic, never park.
                                            $crate::SequenceHead::Violation(
                                                front.name(),
                                                __sp_name(h),
                                            )
                                        } else {
                                            $crate::SequenceHead::Fallthrough
                                        }
                                    }
                                }
                            };
                            // Phase 2: evaluate a gated head outside the
                            // borrow. `PredicateBusy` makes a reentrant
                            // `sequence`/`verify` a diagnosed panic. A caught
                            // panic may let a hook replace the queue; the
                            // gated arm then diagnoses the changed head.
                            let (head_expects, consumed) = match head {
                                $crate::SequenceHead::Fallthrough => (false, None),
                                $crate::SequenceHead::Consume => (true, borrow_sequence(st).pop_front()),
                                $crate::SequenceHead::Gated(pred) => {
                                    let pass = {
                                        let _busy = $crate::PredicateBusy::enter(
                                            &st.0.__sp_predicate_busy,
                                        );
                                        pred($($arg),*)
                                    };
                                    if pass {
                                        // A caught panic inside the predicate
                                        // may have let a panic hook replace the
                                        // queue. Compute the head identity under
                                        // the borrow, then diagnose after it is
                                        // released.
                                        let consumed = {
                                            let mut seq = borrow_sequence(st);
                                            if !matches!(
                                                seq.front(),
                                                Some(SeqAction::$method(Some(head_pred), _))
                                                    if ::std::rc::Rc::ptr_eq(head_pred, &pred)
                                            ) {
                                                drop(seq);
                                                $crate::sequence_changed_panic(
                                                    st.0.__sp_installed_at,
                                                );
                                            }
                                            seq.pop_front()
                                        };
                                        (true, consumed)
                                    } else {
                                        (true, None)
                                    }
                                }
                                $crate::SequenceHead::Violation(expected, fired) => panic!(
                                    "sync point ordering violation: \
                                     expected `{}` next but `{}` fired",
                                    expected,
                                    fired,
                                ),
                            };
                            match consumed {
                                Some(SeqAction::$method(_, f)) => {
                                    f(&st.0.__sp_value $( , $arg)*);
                                }
                                Some(_) => unreachable!(
                                    "shadow-point: consumed a non-matching sequence entry"
                                ),
                                None => {
                                    if idx == 0 && !head_expects {
                                        let fire_once = st.1.$method.take();
                                        if let Some(f) = fire_once {
                                            f(&st.0.__sp_value $( , $arg)*);
                                        }
                                    }
                                }
                            }
                        }
                    )+
                }

                impl<T: 'static> Drop for Owner<T> {
                    fn drop(&mut self) {
                        // The single assertion/reclamation point (D24). Take
                        // the state into a ManuallyDrop so a panic out of the
                        // assertions leaks it instead of running consumer
                        // Drop mid-unwind.
                        let state = std::mem::ManuallyDrop::new(
                            self.state
                                .take()
                                .expect("shadow-point: owner dropped twice"),
                        );
                        assert_fires(&state, true);
                        if std::thread::panicking() {
                            return;
                        }
                        drop(std::mem::ManuallyDrop::into_inner(state));
                    }
                }

                // ── Fire-once handle ─────────────────────────────────

                /// The handle returned by a fire-once registration;
                /// `.fires(n)` pins the count and returns the registration
                /// handle for chaining.
                pub struct Expect<'a, T: 'static> {
                    reg: &'a Guard<T>,
                    hook: Hook,
                }

                impl<'a, T: 'static> Expect<'a, T> {
                    fn new(reg: &'a Guard<T>, hook: Hook) -> Self {
                        Self { reg, hook }
                    }

                    /// Assert the hook fires exactly `n` times; returns the
                    /// registration handle.
                    pub fn fires(self, n: usize) -> &'a Guard<T> {
                        set_expected(guard_state(self.reg), self.hook, n);
                        self.reg
                    }
                }

                // ── Guard ────────────────────────────────────────────

                /// Owns the guarded value and its hook registrations.
                /// Dereferences to the value. The guard stays on the thread
                /// that created it (`!Send`).
                ///
                /// # Drop
                ///
                /// Dropping the guard restores the previous installation.
                /// Counts and sequence steps are checked before the guarded
                /// value is dropped, once nothing is using this installation.
                /// If a drop-time check panics or the thread is already
                /// unwinding, the guarded value's destructor is skipped.
                ///
                /// Drop nested guards of the same module in reverse order.
                /// Dropping the outer guard first detaches the inner guard:
                /// its fires become no-ops, so counts it still expects fail
                /// at its drop. The inner guard's drop then restores the
                /// outer installation with no guard alive, and the outer's
                /// verdict runs only when that slot is replaced or the
                /// thread ends.
                #[clippy::has_significant_drop]
                #[must_use]
                pub struct Guard<T: 'static> {
                    owner: ::std::rc::Rc<Owner<T>>,
                    old: Option<::std::rc::Rc<dyn Hooks>>,
                }

                fn guard_state<T: 'static>(g: &Guard<T>) -> &State<T> {
                    owner_state(&g.owner)
                }

                impl<T: 'static> Guard<T> {
                    $(
                        /// Register a closure for the first fire of this hook
                        /// when no sequence step expects it.
                        ///
                        /// Expects one fire by default. Chain `.fires(n)` for
                        /// a different count. Registering again replaces the
                        /// closure without resetting the count or expectation.
                        pub fn $method(
                            &self,
                            f: impl FnOnce(&T $( , $arg_ty)*) + 'static,
                        ) -> Expect<'_, T> {
                            __sp_hooks::$method(guard_state(self), f);
                            Expect::new(self, Hook::$method)
                        }
                    )+

                    /// Replace the required sequence of hook fires on this guard.
                    ///
                    /// For example, `g.sequence(|s| { s.a(f).b(h); })` requires
                    /// `a` before `b`. Use `s.when(pred).a(f)` to run the step
                    /// only on a fire whose arguments pass `pred`. Every step
                    /// must be consumed.
                    pub fn sequence(&self, f: impl FnOnce(&mut Seq<T>)) {
                        build_sequence(guard_state(self), f);
                    }

                    /// Replace the closures that run on every fire, before
                    /// sequence or one-shot dispatch.
                    ///
                    /// For example, `g.every(|e| { e.a(f); })` runs `f`
                    /// on each fire of `a` on this guard.
                    pub fn every(&self, f: impl FnOnce(&mut Every<T>)) {
                        set_every(guard_state(self), f);
                    }

                    /// Expect exactly `n` fires of `hook` on this guard.
                    ///
                    /// Counts fires regardless of how many closures run.
                    /// Use `n = 0` to require that the hook never fires.
                    /// Returns the guard for chaining.
                    pub fn fires(&self, hook: Hook, n: usize) -> &Self {
                        set_expected(guard_state(self), hook, n);
                        self
                    }

                    /// Check expected counts and require an empty sequence now.
                    ///
                    /// A successful check leaves the guard active. If the
                    /// check panics, drop skips its own checks. If the
                    /// guard is dropped while unwinding, it also skips the
                    /// guarded value's destructor.
                    #[track_caller]
                    pub fn verify(&self) {
                        assert_fires(guard_state(self), false);
                    }
                }

                impl<T: 'static> std::ops::Deref for Guard<T> {
                    type Target = T;
                    fn deref(&self) -> &T {
                        &guard_state(self).0.__sp_value
                    }
                }

                impl<T: 'static> Drop for Guard<T> {
                    fn drop(&mut self) {
                        // Restore TLS first, with the borrow dropped before
                        // the Rc<Owner> field releases — the assertion (in
                        // Owner::drop) then runs after every TLS install is
                        // gone.
                        TL.with(|c| {
                            *(c.borrow_mut()) = self.old.take()
                        });
                    }
                }

                // ── TLS attach ───────────────────────────────────────

                // Constructors live here, not in the public module: the
                // parameter `value` would otherwise collide with a hook
                // constant named `value` in the module's value namespace.
                /// Install this module's hooks for `value` on the current thread.
                #[track_caller]
                pub fn guard<T: 'static>(value: T) -> Guard<T> {
                    let owner = ::std::rc::Rc::new(new_owner(new_state(
                        value,
                        std::panic::Location::caller(),
                    )));
                    // Unsize at the binding, not on the slot write.
                    let handle: ::std::rc::Rc<dyn Hooks> = owner.clone();
                    let old = TL.with(|c| {
                        let mut slot = c.borrow_mut();
                        slot.replace(handle)
                    });
                    Guard { owner, old }
                }
            }

            // ── Public surface (re-exports + constructors) ───────────

            #[doc(inline)]
            pub use __sp_impl::{guard, Guard};
            #[doc(hidden)]
            pub use __sp_impl::{with_dyn, Every, Expect, Seq, When};
        }
    };
}

/// Probe that the generated public items are documented.
///
/// `#[cfg(test)]` so it never enters the published API, and *not*
/// `#[doc(hidden)]` because the lint skips hidden items: the point is to
/// make `define_sp!`'s output publicly reachable under this crate's own
/// `deny(missing_docs)`. A generated item that loses its doc comment
/// breaks `cargo test` here instead of breaking a consumer's build three
/// projects away.
#[cfg(test)]
pub mod sp_docs {
    define_sp! {
        pub mod docs_sp {
            before_probe(key: &u32),
            after_probe(len: usize),
        }
    }
}
