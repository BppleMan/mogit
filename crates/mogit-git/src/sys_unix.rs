use std::cell::{Cell, RefCell};
use std::io::Write;
use std::process::{Child, Command};
use std::ptr;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// POSIX `SIGINT` signal number (`2`).
pub const SIGINT: i32 = 2;
/// POSIX `SIGKILL` signal number (`9`).
pub const SIGKILL: i32 = 9;
/// POSIX `SIGTERM` signal number (`15`).
pub const SIGTERM: i32 = 15;

#[cfg(unix)]
const EPERM: i32 = 1;

const PGID_SLAB_SLOTS: usize = 256;

struct PgidSlab {
    slots: [AtomicI32; PGID_SLAB_SLOTS],
    next: AtomicPtr<PgidSlab>,
}

impl PgidSlab {
    const fn new() -> Self {
        Self {
            slots: [const { AtomicI32::new(0) }; PGID_SLAB_SLOTS],
            next: AtomicPtr::new(ptr::null_mut()),
        }
    }
}

/// Lock-free, append-only slab table of active child process group IDs.
///
/// Fits up to 256 concurrent child process groups inline with zero heap allocation, and chains
/// additional slabs on demand without ever dropping registrations or taking locks so async signal
/// handlers can iterate and `SIGKILL` every registered group safely.
struct PgidTable {
    head: PgidSlab,
}

impl PgidTable {
    const fn new() -> Self {
        Self {
            head: PgidSlab::new(),
        }
    }

    fn register(&self, pgid: i32) {
        if pgid <= 1 {
            return;
        }
        let mut slab = &self.head;
        loop {
            for slot in &slab.slots {
                if slot
                    .compare_exchange(0, pgid, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return;
                }
            }
            let next_ptr = slab.next.load(Ordering::Acquire);
            if !next_ptr.is_null() {
                // SAFETY: appended slabs remain valid for the lifetime of `self`.
                slab = unsafe { &*next_ptr };
                continue;
            }
            let candidate = Box::into_raw(Box::new(PgidSlab::new()));
            match slab.next.compare_exchange(
                ptr::null_mut(),
                candidate,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                // SAFETY: `candidate` was just allocated via `Box::into_raw` and is now owned by `self`.
                Ok(_) => slab = unsafe { &*candidate },
                Err(existing) => {
                    // SAFETY: `candidate` was not published; reclaim it immediately and use `existing`.
                    unsafe {
                        drop(Box::from_raw(candidate));
                        slab = &*existing;
                    }
                }
            }
        }
    }

    fn unregister(&self, pgid: i32) -> bool {
        if pgid <= 1 {
            return false;
        }
        let mut cur: Option<&PgidSlab> = Some(&self.head);
        while let Some(slab) = cur {
            for slot in &slab.slots {
                if slot
                    .compare_exchange(pgid, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return true;
                }
            }
            let next_ptr = slab.next.load(Ordering::Acquire);
            cur = if next_ptr.is_null() {
                None
            } else {
                // SAFETY: appended slabs remain valid for the lifetime of `self`.
                Some(unsafe { &*next_ptr })
            };
        }
        false
    }

    #[cfg(unix)]
    fn force_kill_all(&self) {
        let mut cur: Option<&PgidSlab> = Some(&self.head);
        while let Some(slab) = cur {
            for slot in &slab.slots {
                let pgid = slot.load(Ordering::SeqCst);
                if pgid > 1 {
                    // SAFETY: `kill()` and lock-free atomic loads are POSIX async-signal-safe.
                    unsafe {
                        let _ = ffi::kill(-pgid, SIGKILL);
                    }
                }
            }
            let next_ptr = slab.next.load(Ordering::Acquire);
            cur = if next_ptr.is_null() {
                None
            } else {
                // SAFETY: appended slabs in `GLOBAL_PGIDS` are never freed during process lifetime.
                Some(unsafe { &*next_ptr })
            };
        }
    }
}

impl Drop for PgidTable {
    fn drop(&mut self) {
        let mut next_ptr = *self.head.next.get_mut();
        while !next_ptr.is_null() {
            // SAFETY: exclusive `&mut self` guarantees no concurrent readers; reclaim chained slabs.
            let mut boxed = unsafe { Box::from_raw(next_ptr) };
            next_ptr = *boxed.next.get_mut();
        }
    }
}

static GLOBAL_PGIDS: PgidTable = PgidTable::new();
static SIGNAL_HANDLERS_INIT: Once = Once::new();
static NEXT_TOKEN_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static GLOBAL_CLEANUP_ALLOW_UNTIL: Cell<usize> = const { Cell::new(0) };
    static LOCAL_CLEANUP_ALLOW_UNTIL: RefCell<Vec<(u64, usize)>> = const { RefCell::new(Vec::new()) };
}

/// Encapsulated interrupt signal tracker supporting both the process-global signal state
/// ([`InterruptToken::global`]) and isolated per-test instances ([`InterruptToken::new`])
/// without polluting production paths with test locks.
#[derive(Debug)]
pub struct InterruptToken {
    id: u64,
    interrupted_signal: AtomicI32,
    interrupt_count: AtomicUsize,
    tty_raw_interrupted: AtomicBool,
}

static GLOBAL_INTERRUPT: InterruptToken = InterruptToken::const_global();

impl Default for InterruptToken {
    fn default() -> Self {
        Self::new()
    }
}

impl InterruptToken {
    const fn const_global() -> Self {
        Self {
            id: 0,
            interrupted_signal: AtomicI32::new(0),
            interrupt_count: AtomicUsize::new(0),
            tty_raw_interrupted: AtomicBool::new(false),
        }
    }

    /// Creates a fresh, isolated interrupt token for deterministic parallel testing.
    pub fn new() -> Self {
        Self {
            id: NEXT_TOKEN_ID.fetch_add(1, Ordering::Relaxed),
            interrupted_signal: AtomicI32::new(0),
            interrupt_count: AtomicUsize::new(0),
            tty_raw_interrupted: AtomicBool::new(false),
        }
    }

    /// Returns the process-global interrupt token wired to OS `SIGINT` / `SIGTERM` handlers.
    pub fn global() -> &'static Self {
        &GLOBAL_INTERRUPT
    }

    /// Returns the received interrupt signal number (`SIGINT` / `SIGTERM`), or `0`.
    pub fn interrupted_signal(&self) -> i32 {
        self.interrupted_signal.load(Ordering::SeqCst)
    }

    /// Returns `true` if an interrupt signal has been recorded.
    pub fn is_interrupted(&self) -> bool {
        self.interrupted_signal() != 0
    }

    /// Returns how many interrupt signals have been received.
    pub fn interrupt_count(&self) -> usize {
        self.interrupt_count.load(Ordering::SeqCst)
    }

    /// Returns `true` once a second interrupt arrives (`count >= 2`), requesting immediate `SIGKILL`.
    pub fn is_force_interrupted(&self) -> bool {
        self.interrupt_count() >= 2
    }

    /// Records an interrupt signal and returns the new interrupt count.
    pub fn record_signal(&self, sig: i32) -> usize {
        self.interrupted_signal.store(sig, Ordering::SeqCst);
        self.interrupt_count.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Records an interrupt signal that originated from raw-mode TTY `Ctrl-C` (`!ISIG`).
    pub fn mark_tty_raw_interrupted(&self, sig: i32) {
        self.tty_raw_interrupted.store(true, Ordering::SeqCst);
        let _ = self.record_signal(sig);
    }

    fn is_tty_raw_interrupted(&self) -> bool {
        self.tty_raw_interrupted.load(Ordering::SeqCst)
    }

    fn get_cleanup_allowance(&self) -> usize {
        if self.id == 0 {
            GLOBAL_CLEANUP_ALLOW_UNTIL.with(Cell::get)
        } else {
            LOCAL_CLEANUP_ALLOW_UNTIL.with(|map| {
                map.borrow()
                    .iter()
                    .find(|&&(id, _)| id == self.id)
                    .map_or(0, |&(_, allow)| allow)
            })
        }
    }

    fn replace_cleanup_allowance(&self, new_val: usize) -> usize {
        if self.id == 0 {
            GLOBAL_CLEANUP_ALLOW_UNTIL.with(|c| c.replace(new_val))
        } else {
            LOCAL_CLEANUP_ALLOW_UNTIL.with(|map| {
                let mut entries = map.borrow_mut();
                if let Some(slot) = entries.iter_mut().find(|(id, _)| *id == self.id) {
                    let prev = slot.1;
                    if new_val == 0 {
                        let token_id = self.id;
                        entries.retain(|&(id, _)| id != token_id);
                    } else {
                        slot.1 = new_val;
                    }
                    prev
                } else {
                    if new_val != 0 {
                        entries.push((self.id, new_val));
                    }
                    0
                }
            })
        }
    }

    /// Returns `true` when new non-cleanup subprocesses should be blocked due to an active interrupt.
    pub fn is_blocked(&self) -> bool {
        let count = self.interrupt_count();
        if count == 0 {
            return false;
        }
        let allowed = self.get_cleanup_allowance();
        allowed == 0 || count > allowed
    }

    /// Allows fast local cleanup operations on the current thread after a first interrupt while
    /// still aborting immediately if a second interrupt has arrived or arrives mid-cleanup.
    pub fn with_cleanup<T>(&self, f: impl FnOnce() -> T) -> T {
        struct CleanupGuard<'a> {
            token: &'a InterruptToken,
            prev: usize,
        }
        impl Drop for CleanupGuard<'_> {
            fn drop(&mut self) {
                let _ = self.token.replace_cleanup_allowance(self.prev);
            }
        }

        if self.is_force_interrupted() {
            return f();
        }
        let prev = self.replace_cleanup_allowance(1);
        let _guard = CleanupGuard { token: self, prev };
        f()
    }

    /// Resets all recorded interrupt state on this token.
    pub fn clear(&self) {
        self.interrupted_signal.store(0, Ordering::SeqCst);
        self.interrupt_count.store(0, Ordering::SeqCst);
        self.tty_raw_interrupted.store(false, Ordering::SeqCst);
        let _ = self.replace_cleanup_allowance(0);
    }
}

#[cfg(unix)]
mod ffi {
    use std::ffi::c_int;

    pub(super) type SigHandler = Option<unsafe extern "C" fn(c_int)>;

    #[cfg(any(target_vendor = "apple", target_os = "openbsd"))]
    pub(super) type SigSet = u32;

    #[cfg(any(target_vendor = "apple", target_os = "openbsd"))]
    #[repr(C)]
    pub(super) struct SigAction {
        pub(super) sa_handler: SigHandler,
        pub(super) sa_mask: SigSet,
        pub(super) sa_flags: c_int,
    }

    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    ))]
    #[repr(C)]
    pub(super) struct SigSet {
        val: [std::ffi::c_ulong; 128 / std::mem::size_of::<std::ffi::c_ulong>()],
    }

    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    ))]
    #[repr(C)]
    pub(super) struct SigAction {
        pub(super) sa_handler: SigHandler,
        pub(super) sa_mask: SigSet,
        pub(super) sa_flags: c_int,
        pub(super) sa_restorer: Option<unsafe extern "C" fn()>,
    }

    #[cfg(target_os = "freebsd")]
    #[repr(C)]
    pub(super) struct SigSet {
        bits: [u32; 4],
    }

    #[cfg(target_os = "freebsd")]
    #[repr(C)]
    pub(super) struct SigAction {
        pub(super) sa_handler: SigHandler,
        pub(super) sa_flags: c_int,
        pub(super) sa_mask: SigSet,
    }

    #[cfg(target_os = "netbsd")]
    #[repr(C)]
    pub(super) struct SigSet {
        bits: [u32; 4],
    }

    #[cfg(target_os = "netbsd")]
    #[repr(C)]
    pub(super) struct SigAction {
        pub(super) sa_handler: SigHandler,
        pub(super) sa_mask: SigSet,
        pub(super) sa_flags: c_int,
    }

    unsafe extern "C" {
        pub(super) fn sigemptyset(set: *mut SigSet) -> c_int;
        pub(super) fn sigaction(sig: c_int, act: *const SigAction, oact: *mut SigAction) -> c_int;
        pub(super) fn kill(pid: c_int, sig: c_int) -> c_int;
        pub(super) fn getpid() -> c_int;
    }

    pub(super) fn install_handler(sig: c_int, handler: SigHandler) -> c_int {
        // SAFETY: `SigAction` is a plain C struct of integers and nullable function pointers;
        // zero-initializing and calling `sigemptyset` constructs a valid POSIX `sigaction` value
        // with `sa_flags = 0` (persistent disposition without `SA_RESETHAND`, and `EINTR` wakeup
        // on blocking reads so streaming loops immediately forward signals).
        unsafe {
            let mut act: SigAction = std::mem::zeroed();
            act.sa_handler = handler;
            let _ = sigemptyset(&raw mut act.sa_mask);
            sigaction(sig, &raw const act, std::ptr::null_mut())
        }
    }
}

#[cfg(unix)]
unsafe extern "C" fn on_interrupt_signal(sig: std::ffi::c_int) {
    let new_count = GLOBAL_INTERRUPT.record_signal(sig);
    if new_count >= 2 {
        GLOBAL_PGIDS.force_kill_all();
    }
}

/// Registers an active child process group ID so a second `Ctrl-C` can immediately `SIGKILL`
/// the entire process group even if the group leader has already exited.
pub fn register_child_pgid(pgid: i32) {
    GLOBAL_PGIDS.register(pgid);
}

/// Unregisters a previously registered child process group ID.
pub fn unregister_child_pgid(pgid: i32) {
    let _ = GLOBAL_PGIDS.unregister(pgid);
}

/// RAII guard that registers a spawned child's process group ID for emergency `SIGKILL` on a
/// second interrupt and automatically unregisters it on drop.
#[derive(Debug)]
pub struct PgidGuard(i32);

impl PgidGuard {
    pub fn new(child: &Child) -> Self {
        let pgid = i32::try_from(child.id()).unwrap_or(0);
        Self::from_pgid(pgid)
    }

    pub fn from_pgid(pgid: i32) -> Self {
        register_child_pgid(pgid);
        Self(pgid)
    }

    pub fn pgid(&self) -> i32 {
        self.0
    }
}

impl Drop for PgidGuard {
    fn drop(&mut self) {
        unregister_child_pgid(self.0);
    }
}

/// Isolates `command` into its own process group (`setpgid(0, 0)`) on Unix so signals are
/// forwarded strictly once to the entire child tree without racing terminal `ISIG`.
pub fn configure_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

/// Sends `sig` to process group `-pgid` (falling back to leader `pgid` if `-pgid` returns non-zero).
pub fn signal_process_group(pgid: i32, sig: i32) {
    #[cfg(unix)]
    {
        if pgid > 1 {
            // SAFETY: child was spawned in its own process group (`process_group(0)`), so `-pgid`
            // targets that isolated child process group.
            unsafe {
                if ffi::kill(-pgid, sig) != 0 {
                    let _ = ffi::kill(pgid, sig);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pgid, sig);
    }
}

/// Sends `sig` to `child`'s isolated process group.
pub fn signal_child_group(child: &Child, sig: i32) {
    if let Ok(pgid) = i32::try_from(child.id()) {
        signal_process_group(pgid, sig);
    }
}

/// Returns `true` while any process remains alive in process group `-pgid`.
pub fn process_group_alive(pgid: i32) -> bool {
    #[cfg(unix)]
    {
        if pgid <= 1 {
            return false;
        }
        // SAFETY: signal 0 probes existence of process group `-pgid` without delivering a signal.
        let rc = unsafe { ffi::kill(-pgid, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
        false
    }
}

/// Gracefully terminates a streaming child process group with `SIGTERM`, waits up to `grace` for
/// clean exit, and escalates to `SIGKILL` to reap both the leader and any surviving group members.
pub fn terminate_and_reap_child_group(child: &mut Child, pgid: i32, grace: Duration) {
    #[cfg(unix)]
    {
        signal_process_group(pgid, SIGTERM);
        let deadline = Instant::now() + grace;
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            if Instant::now() >= deadline {
                signal_process_group(pgid, SIGKILL);
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if process_group_alive(pgid) {
            signal_process_group(pgid, SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pgid, grace);
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Installs async-signal-safe `SIGINT` / `SIGTERM` handlers via POSIX `sigaction` so `mogit`
/// cooperatively waits for in-flight child process groups on first `Ctrl-C` and `SIGKILL`s them
/// immediately on second `Ctrl-C`.
pub fn install_signal_handlers() {
    SIGNAL_HANDLERS_INIT.call_once(|| {
        #[cfg(unix)]
        {
            let _ = ffi::install_handler(SIGINT, Some(on_interrupt_signal));
            let _ = ffi::install_handler(SIGTERM, Some(on_interrupt_signal));
        }
    });
}

/// Returns the received interrupt signal number (`SIGINT` / `SIGTERM`), or `0`.
pub fn interrupted_signal() -> i32 {
    GLOBAL_INTERRUPT.interrupted_signal()
}

/// Returns `true` if `SIGINT` or `SIGTERM` has been received.
pub fn is_interrupted() -> bool {
    GLOBAL_INTERRUPT.is_interrupted()
}

/// Returns how many interrupt signals (`SIGINT` / `SIGTERM`) have been received.
pub fn interrupt_count() -> usize {
    GLOBAL_INTERRUPT.interrupt_count()
}

/// Returns `true` once a second `Ctrl-C` / interrupt signal arrives, requesting immediate
/// force-kill (`SIGKILL`) of in-flight child process groups.
pub fn is_force_interrupted() -> bool {
    GLOBAL_INTERRUPT.is_force_interrupted()
}

/// Records an interrupt signal on the process-global tracker.
pub fn mark_interrupted(sig: i32) {
    let _ = GLOBAL_INTERRUPT.record_signal(sig);
}

/// Records an interrupt signal that originated from raw-mode TTY `Ctrl-C` (`!ISIG`), so exit WCE
/// delivers `SIGINT` to the foreground process group (`kill(0, sig)`) and parent shell loops abort.
pub fn mark_tty_raw_interrupted(sig: i32) {
    GLOBAL_INTERRUPT.mark_tty_raw_interrupted(sig);
}

/// Runs fast local cleanup operations even after a first interrupt while aborting immediately if
/// a second interrupt has arrived or arrives during cleanup.
pub fn with_interrupt_cleanup<T>(f: impl FnOnce() -> T) -> T {
    GLOBAL_INTERRUPT.with_cleanup(f)
}

#[doc(hidden)]
pub fn clear_interrupted() {
    GLOBAL_INTERRUPT.clear();
}

/// POSIX Wait-and-Cooperative-Exit (WCE): if `mogit` caught `SIGINT` or `SIGTERM`, flushes stdio,
/// restores `SIG_DFL` via `sigaction`, and re-raises the caught signal so parent shells observe
/// `WIFSIGNALED` and abort loops/pipelines immediately.
pub fn reraise_interrupt_if_needed() {
    #[cfg(unix)]
    {
        if is_force_interrupted() {
            GLOBAL_PGIDS.force_kill_all();
        }
        let sig = interrupted_signal();
        if sig != 0 {
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            let target_pid = if GLOBAL_INTERRUPT.is_tty_raw_interrupted() {
                0
            } else {
                // SAFETY: `getpid()` has no preconditions and is always safe.
                unsafe { ffi::getpid() }
            };
            // Restore default disposition (`SIG_DFL` == `None`) before re-raising.
            let _ = ffi::install_handler(sig, None);
            // SAFETY: re-raising the caught signal to `self` (or foreground pgrp `0` on raw TTY).
            unsafe {
                let _ = ffi::kill(target_pid, sig);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn sigaction_query_succeeds_without_mutating_disposition() {
        // SAFETY: passing null `act` only queries the current disposition into `old`.
        let rc = unsafe {
            let mut old: ffi::SigAction = std::mem::zeroed();
            ffi::sigaction(SIGINT, ptr::null(), &raw mut old)
        };
        assert_eq!(rc, 0, "sigaction query for SIGINT must succeed");
    }

    #[test]
    fn pgid_table_expands_across_multiple_slabs_without_dropping_slots() {
        let table = PgidTable::new();
        let total = PGID_SLAB_SLOTS * 2 + 37;
        for offset in 0..total {
            let synthetic_pgid = 10_000 + i32::try_from(offset).expect("fit i32");
            table.register(synthetic_pgid);
        }
        assert!(
            !table.head.next.load(Ordering::Acquire).is_null(),
            "overflow beyond first slab must allocate a chained slab"
        );
        for offset in 0..total {
            let synthetic_pgid = 10_000 + i32::try_from(offset).expect("fit i32");
            assert!(
                table.unregister(synthetic_pgid),
                "every registered PGID must be retained without silent drops (missing {synthetic_pgid})"
            );
        }
        assert!(!table.unregister(999_999));
    }

    #[test]
    fn isolated_interrupt_token_tracks_cleanup_allowance_per_thread_and_token() {
        let tok_a = InterruptToken::new();
        let tok_b = InterruptToken::new();

        assert!(!tok_a.is_blocked());
        tok_a.record_signal(SIGINT);
        assert!(tok_a.is_interrupted());
        assert!(tok_a.is_blocked());
        assert!(
            !tok_b.is_interrupted() && !tok_b.is_blocked(),
            "isolated token B must remain unaffected by token A"
        );

        tok_a.with_cleanup(|| {
            assert!(!tok_a.is_blocked());
            let sibling_blocked = std::thread::scope(|s| s.spawn(|| tok_a.is_blocked()).join())
                .expect("join sibling");
            assert!(
                sibling_blocked,
                "cleanup allowance must remain strictly thread-local"
            );

            tok_a.record_signal(SIGINT);
            assert!(tok_a.is_force_interrupted());
            assert!(tok_a.is_blocked());
        });
    }
}
