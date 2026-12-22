//! A minimal io_uring submission and completion ring, which the event loop waits
//! in.
//!
//! io_uring is two ring buffers shared with the kernel. Submission queue entries
//! (SQEs) describe operations; completion queue entries (CQEs) carry their
//! results. One io_uring_enter submits what is prepared and waits for a
//! completion.
//!
//! ```text
//!   prep_*()  ->  [ SQ ring ]  --io_uring_enter-->  kernel runs the op
//!                                                          |
//!   next_cqe() <-  [ CQ ring ]  <----completion-----------+
//! ```
//!
//! One wait serves every file descriptor the loop watches and its next deadline
//! together, the deadline as the wait's own timeout. A poll never blocks, so the
//! kernel runs it without a worker thread, and setting up a ring takes about 5 us.
//!
//! File reads are a poor fit. The first one a ring performs has the kernel start
//! a pool of worker threads, which takes 10 to 20 ms, many times what the whole
//! desktop scan takes with plain reads.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::platform::syscall::{
    self, IORING_ENTER_EXT_ARG, IORING_ENTER_GETEVENTS, IORING_FEAT_EXT_ARG,
    IORING_FEAT_SINGLE_MMAP, IORING_OFF_CQ_RING, IORING_OFF_SQ_RING, IORING_OFF_SQES,
    IORING_OP_POLL_ADD, MAP_POPULATE, MAP_SHARED, PROT_READ, PROT_WRITE, RawFd, io_uring_cqe,
    io_uring_getevents_arg, io_uring_params, io_uring_sqe, kernel_timespec,
};

/// An io_uring instance with its mapped rings.
pub struct Ring {
    ring_fd: RawFd,

    // Submission ring, mapped from the kernel.
    sq_ptr: *mut u8,
    sq_map_len: usize,
    sq_khead: *const AtomicU32,
    sq_ktail: *const AtomicU32,
    sq_mask: u32,
    sq_entries: u32,
    sq_array: *mut u32,
    sqes: *mut io_uring_sqe,
    sqes_map_len: usize,

    // Our running tail, published to the kernel only at submit time. The count
    // of unconsumed SQEs is recomputed from tail minus the kernel head at each
    // submit rather than tracked, so a short submit strands no entries.
    sq_tail_local: u32,

    // Completion ring. cq_ptr aliases sq_ptr when the kernel reports a single
    // mapping, in which case cq_map_len stays zero so Drop unmaps it once.
    cq_ptr: *mut u8,
    cq_map_len: usize,
    cq_khead: *const AtomicU32,
    cq_ktail: *const AtomicU32,
    cq_mask: u32,
    cqes: *const io_uring_cqe,

    // Whether a wait can carry its own timeout (IORING_FEAT_EXT_ARG).
    ext_arg: bool,
}

impl Ring {
    /// Create a ring sized for at least `entries` in-flight submissions.
    /// Returns the errno on failure (positive).
    pub fn new(entries: u32) -> Result<Ring, i32> {
        let mut params = io_uring_params::default();
        let fd = syscall::io_uring_setup(entries, &mut params);
        if fd < 0 {
            return Err(-fd);
        }

        // io_uring_setup takes no open flags, so close-on-exec is set here.
        // Without it the ring fd rides through fork/exec into every launched
        // application, which keeps the ring's mappings pinned for as long as
        // that application runs.
        let r = syscall::fcntl(fd, syscall::F_SETFD, syscall::FD_CLOEXEC);
        if r < 0 {
            // SAFETY: fd is the ring just created, closed once on this error
            // path before any mapping exists or the Ring is built.
            unsafe { syscall::close(fd) };
            return Err(-r);
        }

        let sq_ring_bytes =
            params.sq_off.array as usize + params.sq_entries as usize * size_of::<u32>();
        let cq_ring_bytes =
            params.cq_off.cqes as usize + params.cq_entries as usize * size_of::<io_uring_cqe>();
        let single_mmap = params.features & IORING_FEAT_SINGLE_MMAP != 0;

        // With a single mapping the SQ map must cover both rings.
        let sq_map_len = if single_mmap {
            sq_ring_bytes.max(cq_ring_bytes)
        } else {
            sq_ring_bytes
        };

        // SAFETY: a null hint lets the kernel choose the address; the length
        // and ring fd come from the setup call above.
        let sq_ptr = unsafe {
            syscall::mmap(
                core::ptr::null_mut(),
                sq_map_len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_POPULATE,
                fd,
                IORING_OFF_SQ_RING,
            )
        };
        if syscall::mmap_failed(sq_ptr) {
            let e = syscall::mmap_errno(sq_ptr);
            // SAFETY: fd is the open ring from setup.
            unsafe { syscall::close(fd) };
            return Err(e);
        }
        let sq_ptr = sq_ptr as *mut u8;

        let (cq_ptr, cq_map_len) = if single_mmap {
            (sq_ptr, 0)
        } else {
            // SAFETY: same ring fd, separate completion-ring offset.
            let p = unsafe {
                syscall::mmap(
                    core::ptr::null_mut(),
                    cq_ring_bytes,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED | MAP_POPULATE,
                    fd,
                    IORING_OFF_CQ_RING,
                )
            };
            if syscall::mmap_failed(p) {
                let e = syscall::mmap_errno(p);
                // SAFETY: unmap the SQ ring we just mapped, then close the fd.
                unsafe {
                    syscall::munmap(sq_ptr as *mut _, sq_map_len);
                    syscall::close(fd);
                }
                return Err(e);
            }
            (p as *mut u8, cq_ring_bytes)
        };

        let sqes_map_len = params.sq_entries as usize * size_of::<io_uring_sqe>();
        // SAFETY: the SQE array lives at its own ring offset.
        let sqes = unsafe {
            syscall::mmap(
                core::ptr::null_mut(),
                sqes_map_len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_POPULATE,
                fd,
                IORING_OFF_SQES,
            )
        };
        if syscall::mmap_failed(sqes) {
            let e = syscall::mmap_errno(sqes);
            // SAFETY: tear down both ring mappings (or the one shared map) and
            // the fd before bailing.
            unsafe {
                syscall::munmap(sq_ptr as *mut _, sq_map_len);
                if cq_map_len != 0 {
                    syscall::munmap(cq_ptr as *mut _, cq_map_len);
                }
                syscall::close(fd);
            }
            return Err(e);
        }
        let sqes = sqes as *mut io_uring_sqe;

        // SAFETY: every offset is within the mapping the kernel just sized for
        // us; the head/tail words are plain u32 the kernel accesses atomically,
        // so we view them through AtomicU32.
        unsafe {
            let so = &params.sq_off;
            let co = &params.cq_off;
            let sq_mask = *(sq_ptr.add(so.ring_mask as usize) as *const u32);
            let cq_mask = *(cq_ptr.add(co.ring_mask as usize) as *const u32);
            let ring = Ring {
                ring_fd: fd,
                sq_ptr,
                sq_map_len,
                sq_khead: sq_ptr.add(so.head as usize) as *const AtomicU32,
                sq_ktail: sq_ptr.add(so.tail as usize) as *const AtomicU32,
                sq_mask,
                sq_entries: params.sq_entries,
                sq_array: sq_ptr.add(so.array as usize) as *mut u32,
                sqes,
                sqes_map_len,
                sq_tail_local: (*(sq_ptr.add(so.tail as usize) as *const AtomicU32))
                    .load(Ordering::Relaxed),
                cq_ptr,
                cq_map_len,
                cq_khead: cq_ptr.add(co.head as usize) as *const AtomicU32,
                cq_ktail: cq_ptr.add(co.tail as usize) as *const AtomicU32,
                cq_mask,
                cqes: cq_ptr.add(co.cqes as usize) as *const io_uring_cqe,
                ext_arg: params.features & IORING_FEAT_EXT_ARG != 0,
            };
            Ok(ring)
        }
    }

    /// Claim the next free submission slot, zeroed. None when the submission
    /// queue is full (too many ops in flight); the caller submits and retries.
    fn get_sqe(&mut self) -> Option<&mut io_uring_sqe> {
        // SAFETY: head is a kernel-updated atomic in the mapped ring.
        let head = unsafe { (*self.sq_khead).load(Ordering::Acquire) };
        if self.sq_tail_local.wrapping_sub(head) >= self.sq_entries {
            return None;
        }
        let idx = (self.sq_tail_local & self.sq_mask) as usize;
        // SAFETY: idx is masked into [0, sq_entries), in bounds for both the
        // SQE array and the index array.
        unsafe {
            let sqe = &mut *self.sqes.add(idx);
            *sqe = io_uring_sqe::default();
            *self.sq_array.add(idx) = idx as u32;
            self.sq_tail_local = self.sq_tail_local.wrapping_add(1);
            Some(sqe)
        }
    }

    /// Whether submit_and_wait_timeout is available: the kernel is 5.11 or
    /// later.
    pub fn supports_wait_timeout(&self) -> bool {
        self.ext_arg
    }

    /// Publish prepared entries and park until a completion arrives or
    /// timeout_ns passes, whichever is first. Returns the count the kernel
    /// consumed from the submission queue. A timeout and an interrupted wait
    /// both return normally: the caller reaps what is there and checks the
    /// clock, so neither needs telling apart from a completion.
    pub fn submit_and_wait_timeout(&mut self, timeout_ns: u64) -> Result<u32, i32> {
        // SAFETY: release the prepared tail so the kernel sees the new SQEs.
        unsafe { (*self.sq_ktail).store(self.sq_tail_local, Ordering::Release) };
        let ts = kernel_timespec {
            tv_sec: (timeout_ns / 1_000_000_000) as i64,
            tv_nsec: (timeout_ns % 1_000_000_000) as i64,
        };
        // The kernel reads ts during the call, so a local outlives every use.
        let arg = io_uring_getevents_arg {
            ts: &ts as *const kernel_timespec as u64,
            ..Default::default()
        };
        // SAFETY: head is a kernel-updated atomic in the mapped ring.
        let head = unsafe { (*self.sq_khead).load(Ordering::Acquire) };
        let to_submit = self.sq_tail_local.wrapping_sub(head);
        let flags = IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG;
        let ret = syscall::io_uring_enter(self.ring_fd, to_submit, 1, flags, Some(&arg));
        if ret >= 0 {
            return Ok(ret as u32);
        }
        match -ret as i32 {
            syscall::ETIME | syscall::EINTR => Ok(0),
            e => Err(e),
        }
    }

    /// Pop one completion, advancing the ring head so its slot is reusable.
    /// Returns a copy so the caller may submit fresh work while iterating.
    pub fn next_cqe(&mut self) -> Option<io_uring_cqe> {
        // SAFETY: tail is kernel-written; the Acquire pairs with the kernel's
        // release so the cqe contents below are visible.
        let tail = unsafe { (*self.cq_ktail).load(Ordering::Acquire) };
        // SAFETY: head is an atomic in the mapped ring that only this side writes.
        let head = unsafe { (*self.cq_khead).load(Ordering::Relaxed) };
        if head == tail {
            return None;
        }
        let idx = (head & self.cq_mask) as usize;
        // SAFETY: idx is masked in bounds; the cqe is fully written by the
        // kernel before it advanced tail.
        let cqe = unsafe { *self.cqes.add(idx) };
        // SAFETY: publishing the new head frees the slot for the kernel.
        unsafe { (*self.cq_khead).store(head.wrapping_add(1), Ordering::Release) };
        Some(cqe)
    }

    /// Watch a file descriptor for readiness once. poll_mask is a set of poll
    /// event bits, e.g. POLLIN. The caller re-arms after each completion. A
    /// one-shot poll works on every io_uring kernel, unlike multishot poll.
    pub fn prep_poll_add(&mut self, fd: RawFd, poll_mask: u32, user_data: u64) -> Result<(), ()> {
        let sqe = self.get_sqe().ok_or(())?;
        sqe.opcode = IORING_OP_POLL_ADD;
        sqe.fd = fd;
        sqe.op_flags = poll_mask;
        sqe.user_data = user_data;
        Ok(())
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        // SAFETY: each pointer and length is one this Ring mapped in new and has
        // not unmapped; cq is unmapped only when it had its own mapping.
        unsafe {
            syscall::munmap(self.sqes as *mut _, self.sqes_map_len);
            if self.cq_map_len != 0 {
                syscall::munmap(self.cq_ptr as *mut _, self.cq_map_len);
            }
            syscall::munmap(self.sq_ptr as *mut _, self.sq_map_len);
            syscall::close(self.ring_fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use crate::platform::syscall::Fd;
    use crate::platform::uring::*;

    // A sandbox can forbid io_uring through seccomp. That is a limit of where
    // the tests run, so they return early there.

    /// A poll on a pipe with data waiting completes at once, well inside the
    /// wait's timeout. The event loop learns of Wayland events this way.
    #[test]
    fn a_wait_ends_when_a_polled_pipe_is_readable() {
        let Ok(mut ring) = Ring::new(8) else {
            return;
        };
        let mut fds = [0i32; 2];
        assert_eq!(syscall::pipe2(&mut fds, 0), 0);
        let (rd, wr) = (Fd::new(fds[0]), Fd::new(fds[1]));
        assert_eq!(syscall::write_fd(wr.as_raw_fd(), &[7]), 1);

        let pollin = syscall::POLLIN as u32;
        assert_eq!(ring.prep_poll_add(rd.as_raw_fd(), pollin, 42), Ok(()));
        let start = Instant::now();
        assert_eq!(ring.submit_and_wait_timeout(5_000_000_000), Ok(1));
        assert!(start.elapsed() < Duration::from_secs(1));

        let cqe = ring.next_cqe().expect("poll completion");
        assert_eq!(cqe.user_data, 42);
        assert!(
            cqe.res > 0 && cqe.res as u32 & pollin != 0,
            "POLLIN should be set, got {}",
            cqe.res
        );
        assert!(ring.next_cqe().is_none());
    }

    /// A wait with nothing to complete returns once its timeout passes.
    #[test]
    fn a_wait_ends_at_its_timeout() {
        let Ok(mut ring) = Ring::new(8) else {
            return;
        };
        assert!(
            ring.supports_wait_timeout(),
            "the event loop needs Linux 5.11"
        );
        let start = Instant::now();
        assert_eq!(ring.submit_and_wait_timeout(20_000_000), Ok(0));
        let waited = start.elapsed();
        assert!(ring.next_cqe().is_none());
        assert!(
            waited >= Duration::from_millis(20),
            "returned after {waited:?}"
        );
    }
}
