fn with_spawn_lock<T>(operation: impl FnOnce() -> T) -> T {
    // On macOS pipe() and setting FD_CLOEXEC are separate calls. A concurrent
    // spawn in that gap keeps the writer open and delays an unrelated child's EOF.
    #[cfg(target_os = "macos")]
    let _guard = {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    operation()
}
