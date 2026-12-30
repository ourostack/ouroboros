//! How soon the system runs a thread, next to everything else that wants a processor.

/// Runs the calling thread ahead of builds and other background work, for what a person waits for.
/// macOS otherwise lines it up with them, and a busy Mac kept a chat's turn waiting about half a
/// minute before it could ask its model (#4819). Threads and programs it starts keep their own
/// place. Elsewhere it changes nothing.
pub fn run_ahead() {
    #[cfg(target_vendor = "apple")]
    // SAFETY: it takes no pointers and changes only the calling thread. Refused, the thread runs
    // as it did.
    #[allow(unsafe_code)]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0);
    }
}

/// Whether the calling thread runs ahead, as [`run_ahead`] makes it. Never true where that changes
/// nothing.
pub fn runs_ahead() -> bool {
    #[cfg(target_vendor = "apple")]
    {
        let mut class = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
        // SAFETY: `class` is live for the call, and the priority may be null.
        #[allow(unsafe_code)]
        let read = unsafe {
            libc::pthread_get_qos_class_np(
                libc::pthread_self(),
                &raw mut class,
                std::ptr::null_mut(),
            )
        };
        read == 0
            && class as libc::c_uint == libc::qos_class_t::QOS_CLASS_USER_INITIATED as libc::c_uint
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        false
    }
}

/// What a thread that does work the calling one waits for runs first, so it goes ahead when that
/// one does.
pub fn alike() -> fn() {
    if runs_ahead() { run_ahead } else { || {} }
}

#[cfg(all(test, target_vendor = "apple"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_the_thread_somebody_waits_for_goes_ahead() {
        let alike = || {
            let first = alike();
            let started = std::thread::spawn(move || {
                first();
                runs_ahead()
            });
            started.join().unwrap()
        };
        let ahead = std::thread::spawn(move || {
            let before = (runs_ahead(), alike());
            run_ahead();
            let started = std::thread::spawn(runs_ahead).join().unwrap();
            (before, runs_ahead(), started, alike())
        });
        assert_eq!(ahead.join().unwrap(), ((false, false), true, false, true));
    }
}
