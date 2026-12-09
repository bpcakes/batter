use batter_core::{
    BoxError,
    admission::{Admission, BlockingError, Bulkhead, BulkheadCapacity},
    cleanup::CleanupBudget,
    command::{Command, CommandCause, CommandFailure},
    lifecycle::{ShutdownBudget, Supervisor},
    operation::{OperationContext, OperationOwner},
    startup::{ApplicationError, Startup, StartupCause, StartupError},
};
use std::{
    any::Any,
    fs::File,
    io::Write,
    os::fd::AsFd,
    panic::{self, Location, PanicHookInfo, catch_unwind},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, ThreadId},
    time::Duration,
};
use tokio::runtime::Builder;

pub(crate) const SECRET: &str = "postgres://fixture:panic-secret-6f1c@localhost/database";
pub(crate) const SECRET_CORE: &str = "panic-secret-6f1c";
const BUDGET: Duration = Duration::from_secs(5);
const TOO_MANY_OPEN_FILES: i32 = 24;

pub(crate) fn run(scenario: &str) {
    match scenario {
        "default-hook" => caught(),
        "caught" => {
            install();
            caught();
        }
        "uncaught-default" => uncaught(),
        "uncaught" => {
            install();
            uncaught();
        }
        "tokio-current-thread" => {
            install();
            tokio_task(Flavor::CurrentThread);
        }
        "tokio-multi-thread" => {
            install();
            tokio_task(Flavor::MultiThread);
        }
        "std-thread" => {
            install();
            std_thread();
        }
        "stderr-lock-held" => {
            install();
            stderr_lock_held();
        }
        "descriptor-limit" => {
            install();
            descriptor_limit();
        }
        "entrypoints" => entrypoints(),
        _ => panic!("unknown panic hook scenario"),
    }
}

pub(crate) fn mark(event: &str) {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "\nbatter-fixture:{event}").unwrap();
    stdout.flush().unwrap();
}

fn install() {
    panic::set_hook(batter_core::redacting_panic_hook());
    mark("hook-installed");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Payload {
    Literal,
    Message,
    UnwrapDebug,
    Opaque,
}

#[derive(Debug, PartialEq, Eq)]
struct Credential(&'static str);

fn connect() -> Result<(), Credential> {
    Err(Credential(SECRET))
}

#[track_caller]
fn leak(payload: Payload) -> ! {
    let site = Location::caller();
    mark(&format!(
        "site:{}:{}:{}",
        site.file(),
        site.line(),
        site.column()
    ));
    match payload {
        Payload::Literal => panic!("postgres://fixture:panic-secret-6f1c@localhost/database"),
        Payload::Message => panic!("connection failed: {SECRET}"),
        Payload::UnwrapDebug => {
            connect().unwrap();
            unreachable!("unwrap of an error returned")
        }
        Payload::Opaque => panic::panic_any(Credential(SECRET)),
    }
}

struct Unwound(&'static str);

impl Drop for Unwound {
    fn drop(&mut self) {
        if thread::panicking() {
            mark(&format!("unwound:{}", self.0));
        }
    }
}

fn assert_payload(payload: &(dyn Any + Send), expected: Payload) {
    let intact = match expected {
        Payload::Literal => payload.downcast_ref::<&'static str>() == Some(&SECRET),
        Payload::Message => payload
            .downcast_ref::<String>()
            .is_some_and(|message| *message == format!("connection failed: {SECRET}")),
        Payload::UnwrapDebug => payload
            .downcast_ref::<String>()
            .is_some_and(|message| message.contains(SECRET_CORE)),
        Payload::Opaque => payload.downcast_ref::<Credential>() == Some(&Credential(SECRET)),
    };
    assert!(intact, "{expected:?} payload changed");
}

fn caught() {
    let literal = catch_unwind(|| {
        let _frame = Unwound("literal");
        leak(Payload::Literal)
    });
    let message = catch_unwind(|| {
        let _frame = Unwound("message");
        leak(Payload::Message)
    });
    let unwrap_debug = catch_unwind(|| {
        let _frame = Unwound("unwrap-debug");
        leak(Payload::UnwrapDebug)
    });
    let opaque = catch_unwind(|| {
        let _frame = Unwound("opaque");
        leak(Payload::Opaque)
    });
    assert_payload(&*literal.expect_err("panicked"), Payload::Literal);
    assert_payload(&*message.expect_err("panicked"), Payload::Message);
    assert_payload(&*unwrap_debug.expect_err("panicked"), Payload::UnwrapDebug);
    assert_payload(&*opaque.expect_err("panicked"), Payload::Opaque);
    mark("payloads-intact");
}

fn uncaught() {
    let _frame = Unwound("uncaught");
    leak(Payload::Message)
}

#[derive(Clone, Copy)]
enum Flavor {
    CurrentThread,
    MultiThread,
}

fn tokio_task(flavor: Flavor) {
    let runtime = match flavor {
        Flavor::CurrentThread => Builder::new_current_thread().enable_all().build(),
        Flavor::MultiThread => Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build(),
    }
    .unwrap();
    let caller = thread::current().id();
    let ran_on: Arc<Mutex<Option<ThreadId>>> = Arc::default();
    let recorded = Arc::clone(&ran_on);
    runtime.block_on(async move {
        let joined = tokio::spawn(async move {
            *recorded.lock().unwrap() = Some(thread::current().id());
            let _frame = Unwound("task");
            leak(Payload::Message);
        })
        .await;
        let error = joined.expect_err("the task panicked");
        assert!(error.is_panic());
        assert_payload(&*error.into_panic(), Payload::Message);
        assert_eq!(tokio::spawn(async { 7 }).await.unwrap(), 7);
    });
    let ran_on = ran_on.lock().unwrap().expect("the task ran");
    mark(if ran_on == caller {
        "task-on-caller-thread"
    } else {
        "task-on-worker-thread"
    });
    mark("payloads-intact");
}

fn std_thread() {
    let joined = thread::Builder::new()
        .name("named-worker".to_owned())
        .spawn(|| {
            let _frame = Unwound("thread");
            leak(Payload::Message)
        })
        .unwrap()
        .join();
    assert_payload(&*joined.expect_err("the thread panicked"), Payload::Message);
    mark("payloads-intact");
}

fn stderr_lock_held() {
    let (locked, wait_for_lock) = mpsc::channel();
    let (release, wait_for_release) = mpsc::channel::<()>();
    let holder = thread::spawn(move || {
        let guard = std::io::stderr().lock();
        locked.send(()).unwrap();
        let _ = wait_for_release.recv();
        drop(guard);
    });
    wait_for_lock.recv().unwrap();
    let unwound = catch_unwind(|| {
        let _frame = Unwound("lock-held");
        leak(Payload::Message)
    })
    .expect_err("the closure panicked");
    mark("reported-while-locked");
    release.send(()).unwrap();
    holder.join().unwrap();
    assert_payload(&*unwound, Payload::Message);
    mark("payloads-intact");
}

fn descriptor_limit() {
    let mut held = Vec::new();
    loop {
        match File::open("/dev/null") {
            Ok(file) => held.push(file),
            Err(error) if error.raw_os_error() == Some(TOO_MANY_OPEN_FILES) => break,
            Err(error) => panic!("unexpected open failure: {error}"),
        }
        assert!(held.len() < 4096, "the descriptor limit was not applied");
    }
    assert!(std::io::stderr().as_fd().try_clone_to_owned().is_err());
    mark("descriptors-exhausted");
    let unwound = catch_unwind(|| {
        let _frame = Unwound("descriptor-limit");
        leak(Payload::Message)
    })
    .expect_err("the closure panicked");
    drop(held);
    assert_payload(&*unwound, Payload::Message);
    mark("payloads-intact");
}

struct Sentinel {
    address: *const (),
    seen: Arc<AtomicUsize>,
}

impl Sentinel {
    fn install() -> Self {
        let seen = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&seen);
        let hook: Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync> = Box::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        let address = ptr::from_ref(&*hook).cast::<()>();
        panic::set_hook(hook);
        Self { address, seen }
    }

    fn is_installed(&self) -> bool {
        let hook = panic::take_hook();
        let same = ptr::addr_eq(ptr::from_ref(&*hook), self.address);
        panic::set_hook(hook);
        same
    }

    fn seen(&self) -> usize {
        self.seen.load(Ordering::SeqCst)
    }

    fn require_kept(&self, after: &str) {
        assert!(self.is_installed(), "the hook was replaced after {after}");
        mark(&format!("hook-kept:{after}"));
    }
}

fn entrypoints() {
    let sentinel = Sentinel::install();
    sentinel.require_kept("installed");
    drop(batter_core::redacting_panic_hook());
    sentinel.require_kept("constructor");
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let before = sentinel.seen();
        command_work_panics().await;
        assert_eq!(sentinel.seen(), before + 1);
        sentinel.require_kept("command");
        let before = sentinel.seen();
        startup_initializer_panics().await;
        assert_eq!(sentinel.seen(), before + 1);
        sentinel.require_kept("startup");
        let before = sentinel.seen();
        blocking_closure_panics().await;
        assert_eq!(sentinel.seen(), before + 1);
        sentinel.require_kept("run-blocking");
    });
    controls(&sentinel);
}

fn controls(sentinel: &Sentinel) {
    let before = sentinel.seen();
    let saved = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    catch_unwind(|| panic!("swapped")).expect_err("panicked");
    panic::set_hook(saved);
    assert!(
        sentinel.is_installed(),
        "identity cannot see a restored swap"
    );
    assert_eq!(
        sentinel.seen(),
        before,
        "the swapped-out hook saw the panic"
    );
    mark("control:swap-counted");
    let inner = panic::take_hook();
    panic::set_hook(Box::new(move |info| inner(info)));
    assert!(!sentinel.is_installed(), "identity missed a wrapper");
    mark("control:wrapper-seen");
}

fn context() -> OperationContext {
    OperationOwner::new(BUDGET).unwrap().into_context()
}

fn cleanup_budget() -> CleanupBudget {
    CleanupBudget::new(BUDGET, BUDGET, Duration::from_secs(1)).unwrap()
}

fn command_work() -> Result<(), BoxError> {
    panic!("command work")
}

async fn command_work_panics() {
    let owner = Command::new(context(), cleanup_budget(), |_scope| {
        Box::pin(async { command_work() })
    })
    .start_with_unix_signals()
    .expect("command listeners install");
    let Err(CommandFailure::Report(report)) = owner.finish().await else {
        panic!("a panicking command did not fail with a report");
    };
    assert!(matches!(report.work, Err(CommandCause::Panicked(_))));
}

fn initializer() -> Result<(), ApplicationError> {
    panic!("initializer")
}

async fn startup_initializer_panics() {
    let second = Duration::from_secs(1);
    let budget = ShutdownBudget::new(second, second, second, cleanup_budget()).unwrap();
    let starting = Startup::protected(
        Supervisor::new(budget),
        context(),
        cleanup_budget(),
        async |_scope| initializer(),
    )
    .with_unix_signals("signals")
    .start();
    let Err(StartupError::Failed(failure)) = starting.finish_with_output().await else {
        panic!("a panicking initializer did not fail startup");
    };
    assert!(matches!(failure.cause, StartupCause::Panicked(_)));
}

fn blocking_work() {
    panic!("blocking closure")
}

async fn blocking_closure_panics() {
    let bulkhead = Bulkhead::new(BulkheadCapacity::new(1).unwrap());
    let outcome = bulkhead
        .run_blocking(&context(), Admission::Reject, blocking_work)
        .await;
    assert!(matches!(outcome, Err(BlockingError::Panicked(_))));
}
