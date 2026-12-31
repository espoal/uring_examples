extern crate liburing_rs;

use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::ptr;
use liburing_rs::*;

const SOCKET_PATH: &str = "/tmp/uds.sock";

// `user_data` tags so we can tell completions apart.
const ACCEPT: u64 = 1;
const RECV: u64 = 2;
const SIGNAL: u64 = 3;

pub fn main() {
    // Block SIGINT/SIGTERM and receive them through a signalfd instead, so a
    // Ctrl+C arrives as an ordinary io_uring completion. Do this before any
    // other threads exist so they inherit the mask.
    let signal_fd = unsafe {
        let mut mask: libc::sigset_t = zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGINT);
        libc::sigaddset(&mut mask, libc::SIGTERM);
        let r = libc::sigprocmask(libc::SIG_BLOCK, &mask, ptr::null_mut());
        assert_eq!(r, 0, "sigprocmask failed: {}", io::Error::last_os_error());
        let fd = libc::signalfd(-1, &mask, libc::SFD_CLOEXEC);
        assert!(fd >= 0, "signalfd failed: {}", io::Error::last_os_error());
        OwnedFd::from_raw_fd(fd)
    };

    // Buffers the kernel writes into. Declared before the ring so they are
    // dropped after it, i.e. they outlive any operation still in flight.
    let mut siginfo: libc::signalfd_siginfo = unsafe { zeroed() };
    let mut buffs = vec![0u8; 4096];

    let mut ring = unsafe { zeroed::<io_uring>() };
    let ring = &raw mut ring;
    let r = unsafe { io_uring_queue_init(64, ring, 0) };
    assert_eq!(r, 0);

    // Remove a socket file left over from a previous run, or bind fails.
    let _ = std::fs::remove_file(SOCKET_PATH);
    let listener = UnixListener::bind(SOCKET_PATH).expect("failed to bind socket");

    // Queue the signalfd read and the accept together.
    unsafe {
        let sqe = io_uring_get_sqe(ring);
        assert!(!sqe.is_null());
        io_uring_prep_read(
            sqe,
            signal_fd.as_raw_fd(),
            (&raw mut siginfo).cast(),
            size_of::<libc::signalfd_siginfo>() as u32,
            0,
        );
        io_uring_sqe_set_data64(sqe, SIGNAL);

        let sqe = io_uring_get_sqe(ring);
        assert!(!sqe.is_null());
        io_uring_prep_accept(sqe, listener.as_raw_fd(), ptr::null_mut(), ptr::null_mut(), 0);
        io_uring_sqe_set_data64(sqe, ACCEPT);
    }

    // The accepted connection; closed when dropped.
    let mut conn: Option<OwnedFd> = None;
    // Process exit status; set to 128 + signal number when a signal stops us.
    let mut exit_code = 0;

    loop {
        let n = unsafe { io_uring_submit(ring) };
        assert!(n >= 0, "io_uring_submit failed: {}", io::Error::from_raw_os_error(-n));

        let mut cqe = ptr::null_mut::<io_uring_cqe>();
        let r = unsafe { io_uring_wait_cqe(ring, &raw mut cqe) };
        assert_eq!(r, 0, "io_uring_wait_cqe failed: {}", io::Error::from_raw_os_error(-r));
        assert!(!cqe.is_null());

        let (user_data, res) = unsafe { ((*cqe).user_data, (*cqe).res) };
        // Mark the CQE as seen so its slot can be reused.
        unsafe { io_uring_cqe_seen(ring, cqe) };

        match user_data {
            SIGNAL => {
                if res < 0 {
                    eprintln!("signalfd read failed: {}", io::Error::from_raw_os_error(-res));
                } else {
                    println!("received signal {}, shutting down", siginfo.ssi_signo);
                    // Shell convention: 130 for SIGINT, 143 for SIGTERM.
                    exit_code = 128 + siginfo.ssi_signo as i32;
                }
                break;
            }
            ACCEPT => {
                if res < 0 {
                    eprintln!("accept failed: {}", io::Error::from_raw_os_error(-res));
                    break;
                }
                let fd = unsafe { OwnedFd::from_raw_fd(res) };
                queue_recv(ring, fd.as_raw_fd(), &mut buffs);
                conn = Some(fd);
            }
            RECV => {
                if res < 0 {
                    eprintln!("recv failed: {}", io::Error::from_raw_os_error(-res));
                    break;
                }
                if res == 0 {
                    println!("peer closed the connection");
                    break;
                }
                let data = &buffs[..res as usize];
                println!("received {res} bytes: {}", String::from_utf8_lossy(data));

                let fd = conn.as_ref().expect("recv completed without a connection");
                queue_recv(ring, fd.as_raw_fd(), &mut buffs);
            }
            other => panic!("unexpected user_data {other}"),
        }
    }

    // Teardown the ring. This cancels whatever is still pending (the signalfd
    // read or a recv), before the buffers and fds are dropped.
    unsafe { io_uring_queue_exit(ring) };

    drop(conn);
    drop(listener);
    let _ = std::fs::remove_file(SOCKET_PATH);

    std::process::exit(exit_code);
}

/// Queue a recv into `buffs`. The buffer must not be moved or resized until
/// the completion arrives.
fn queue_recv(ring: *mut io_uring, fd: i32, buffs: &mut [u8]) {
    unsafe {
        let sqe = io_uring_get_sqe(ring);
        assert!(!sqe.is_null());
        io_uring_prep_recv(sqe, fd, buffs.as_mut_ptr().cast(), buffs.len(), 0);
        io_uring_sqe_set_data64(sqe, RECV);
    }
}
