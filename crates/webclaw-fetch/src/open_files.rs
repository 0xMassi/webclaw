/// Raise this process's soft limit on open files to 10,240, or to the hard
/// limit when that is lower.
///
/// Meant for the start of a program. It never lowers the limit, does nothing
/// outside Unix, and leaves the limit as it was when the system refuses.
/// Child processes started later inherit the raised limit.
pub fn raise_open_file_limit() {
    #[cfg(unix)]
    {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        let limit = getrlimit(Resource::Nofile);
        let target = limit.maximum.unwrap_or(u64::MAX).min(10_240);
        if limit.current.is_some_and(|soft| soft < target) {
            let _ = setrlimit(
                Resource::Nofile,
                Rlimit {
                    current: Some(target),
                    ..limit
                },
            );
        }
    }
}
