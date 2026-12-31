//! How soon the system runs a thread, next to everything else that wants a processor.

/// Runs the calling thread ahead of builds and other background work, because a person waits for
/// what it does. macOS otherwise lines it up with them, and a busy Mac kept a chat's turn waiting
/// about half a minute before it could ask its model (#4819). Threads and programs it starts keep
/// their own place. Elsewhere it changes nothing.
pub fn someone_waits() {
    #[cfg(target_vendor = "apple")]
    // SAFETY: it takes no pointers and changes only the calling thread. Refused, the thread runs
    // as it did.
    #[allow(unsafe_code)]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0);
    }
}

#[cfg(all(test, target_vendor = "apple"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The calling thread's class, as macOS has it.
    fn class() -> libc::c_uint {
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
        assert_eq!(read, 0);
        class as libc::c_uint
    }

    #[test]
    fn only_the_thread_somebody_waits_for_goes_ahead() {
        let (raised, started) = std::thread::spawn(|| {
            someone_waits();
            (class(), std::thread::spawn(class).join().unwrap())
        })
        .join()
        .unwrap();
        let ahead = libc::qos_class_t::QOS_CLASS_USER_INITIATED as libc::c_uint;
        assert_eq!(raised, ahead);
        assert_ne!(started, ahead);
    }
}
