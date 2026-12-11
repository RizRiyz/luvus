use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::MasterPty;

use crate::event::AppEvent;
use crate::ids::PaneId;
use crate::terminal::vt::VtEngine;

use super::super::input::{QueuedInput, Reservation};
use super::super::{InputAction, PTY_READ_BUFFER_BYTES};

// Drain enough output per readiness edge to amortize parser locking and app
// wakeups during bulk output, while retaining a hard fairness bound for input.
const IO_BUDGET: usize = 64 * 1024;
const HISTORY_COMPACTION_QUIET: Duration = Duration::from_millis(100);
const HISTORY_COMPACTION_MAX_DEFER: Duration = Duration::from_millis(500);

pub(crate) struct WakePipe {
    read: OwnedFd,
    write: OwnedFd,
}

impl WakePipe {
    pub(super) fn new() -> io::Result<Self> {
        let mut fds = [-1; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful pipe call initializes two independently owned
        // descriptors. They are transferred into OwnedFd exactly once.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_nonblocking_cloexec(read.as_raw_fd())?;
        set_nonblocking_cloexec(write.as_raw_fd())?;
        Ok(Self { read, write })
    }

    pub(crate) fn wake(&self) {
        let byte = [1u8];
        // The pipe is nonblocking and acts as an edge coalescer. EAGAIN means a
        // prior byte already guarantees that poll will wake.
        let _ = unsafe { libc::write(self.write.as_raw_fd(), byte.as_ptr().cast(), byte.len()) };
    }

    fn drain(&self) {
        let mut bytes = [0u8; 64];
        loop {
            let count = unsafe {
                libc::read(
                    self.read.as_raw_fd(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                )
            };
            if count <= 0 {
                break;
            }
        }
    }
}

fn set_nonblocking_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let descriptor_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if descriptor_flags < 0
        || unsafe { libc::fcntl(fd, libc::F_SETFD, descriptor_flags | libc::FD_CLOEXEC) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn duplicate_nonblocking(fd: RawFd) -> io::Result<OwnedFd> {
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_DUPFD_CLOEXEC returned a new owned descriptor.
    let duplicate = unsafe { OwnedFd::from_raw_fd(duplicate) };
    set_nonblocking_cloexec(duplicate.as_raw_fd())?;
    Ok(duplicate)
}

enum PendingWrite {
    Bytes {
        bytes: Vec<u8>,
        offset: usize,
        _reservation: Option<Reservation>,
    },
    SubmitDelay {
        settle: Duration,
        deadline: Option<Instant>,
        reservation: Option<Reservation>,
    },
}

impl PendingWrite {
    fn bytes(bytes: Vec<u8>) -> Option<Self> {
        (!bytes.is_empty()).then_some(Self::Bytes {
            bytes,
            offset: 0,
            _reservation: None,
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn start(
    id: PaneId,
    master: &(dyn MasterPty + Send),
    input: mpsc::Receiver<QueuedInput>,
    wake_slot: Arc<OnceLock<Arc<WakePipe>>>,
    engine: Arc<Mutex<dyn VtEngine>>,
    app_tx: mpsc::Sender<AppEvent>,
    data_pending: Arc<AtomicBool>,
    resume_pending: Arc<AtomicBool>,
    content_revision: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    resume: Arc<Mutex<crate::terminal::program_resume::ProgramResume>>,
) -> io::Result<()> {
    let source = master
        .as_raw_fd()
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "PTY has no Unix descriptor"))?;
    let master = duplicate_nonblocking(source)?;
    let wake = Arc::new(WakePipe::new()?);
    wake_slot.set(wake.clone()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "PTY actor wake pipe was already installed",
        )
    })?;
    thread::Builder::new()
        .name(format!("luvus-pty-actor-{}", id.0))
        .spawn(move || {
            actor_loop(
                id,
                master,
                input,
                wake,
                engine,
                app_tx,
                data_pending,
                resume_pending,
                content_revision,
                cancelled,
                resume,
            );
        })?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn actor_loop(
    id: PaneId,
    master: OwnedFd,
    input: mpsc::Receiver<QueuedInput>,
    wake: Arc<WakePipe>,
    engine: Arc<Mutex<dyn VtEngine>>,
    app_tx: mpsc::Sender<AppEvent>,
    data_pending: Arc<AtomicBool>,
    resume_pending: Arc<AtomicBool>,
    content_revision: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    resume: Arc<Mutex<crate::terminal::program_resume::ProgramResume>>,
) {
    let mut pending = VecDeque::new();
    let mut read_buffer = [0u8; PTY_READ_BUFFER_BYTES];
    let mut resume_scratch = Vec::new();
    let mut history_compaction_started = None;
    let mut history_compaction_deadline = None;
    loop {
        wake.drain();
        drain_input(&input, &mut pending);
        if cancelled.load(Ordering::Acquire) {
            break;
        }

        let now = Instant::now();
        if history_compaction_deadline.is_none()
            && engine
                .lock()
                .is_ok_and(|terminal| terminal.history_maintenance_pending())
        {
            history_compaction_started = Some(now);
            history_compaction_deadline = Some(now + HISTORY_COMPACTION_QUIET);
        }
        arm_or_finish_submit_delay(&mut pending, now);
        let wants_write = matches!(pending.front(), Some(PendingWrite::Bytes { .. }));
        let output_deadline = engine
            .lock()
            .ok()
            .and_then(|terminal| terminal.output_deadline());
        let timeout = poll_timeout(&pending, history_compaction_deadline, output_deadline, now);
        let mut fds = [
            libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN | if wants_write { libc::POLLOUT } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: wake.read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if result < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if result == 0 {
            if output_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                let expired = engine
                    .lock()
                    .is_ok_and(|mut terminal| terminal.expire_output(Instant::now()));
                if expired {
                    content_revision.fetch_add(1, Ordering::Release);
                    if !data_pending.swap(true, Ordering::AcqRel)
                        && app_tx.send(AppEvent::PtyData(id)).is_err()
                    {
                        break;
                    }
                }
            }
            if history_compaction_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                let more = engine
                    .lock()
                    .is_ok_and(|mut terminal| terminal.finish_output_batch_step());
                history_compaction_deadline = more.then(Instant::now);
                if !more {
                    history_compaction_started = None;
                }
            }
            continue;
        }
        if fds[1].revents & libc::POLLIN != 0 {
            wake.drain();
            drain_input(&input, &mut pending);
        }
        if cancelled.load(Ordering::Acquire) {
            break;
        }

        arm_or_finish_submit_delay(&mut pending, Instant::now());
        if fds[0].revents & libc::POLLOUT != 0
            && write_pending(master.as_raw_fd(), &mut pending).is_err()
        {
            break;
        }

        let terminal_events = fds[0].revents;
        if terminal_events & (libc::POLLIN | libc::POLLHUP) != 0 {
            match read_available(
                master.as_raw_fd(),
                &mut read_buffer,
                &mut resume_scratch,
                &engine,
                &content_revision,
                &resume,
                &resume_pending,
            ) {
                Ok((ReadState::Data, resume_wake)) => {
                    let now = Instant::now();
                    let started = *history_compaction_started.get_or_insert(now);
                    history_compaction_deadline = Some(
                        (now + HISTORY_COMPACTION_QUIET)
                            .min(started + HISTORY_COMPACTION_MAX_DEFER),
                    );
                    let data_wake = !data_pending.swap(true, Ordering::AcqRel);
                    if (data_wake || resume_wake) && app_tx.send(AppEvent::PtyData(id)).is_err() {
                        break;
                    }
                }
                Ok((ReadState::WouldBlock, resume_wake))
                    if terminal_events & libc::POLLHUP == 0 =>
                {
                    if resume_wake && app_tx.send(AppEvent::PtyData(id)).is_err() {
                        break;
                    }
                }
                Ok((ReadState::WouldBlock | ReadState::Eof, _)) | Err(_) => {
                    let expired = engine.lock().is_ok_and(|mut terminal| {
                        let Some(deadline) = terminal.output_deadline() else {
                            return false;
                        };
                        terminal.expire_output(deadline)
                    });
                    if expired {
                        content_revision.fetch_add(1, Ordering::Release);
                        let _ = data_pending.swap(true, Ordering::AcqRel);
                        let _ = app_tx.send(AppEvent::PtyData(id));
                    }
                    break;
                }
            }
        }
        if terminal_events & (libc::POLLERR | libc::POLLNVAL) != 0 {
            break;
        }
        if history_compaction_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            let more = engine
                .lock()
                .is_ok_and(|mut terminal| terminal.finish_output_batch_step());
            // Yield the lock and service descriptor input/output before each
            // continuation. No timer remains once the backlog is drained.
            history_compaction_deadline = more.then(Instant::now);
            if !more {
                history_compaction_started = None;
            }
        }
    }
    // Preserve bounded memory when a pane exits or is cancelled before its
    // quiet-period deadline fires.
    if history_compaction_deadline.is_some() {
        while engine
            .lock()
            .is_ok_and(|mut terminal| terminal.finish_output_batch_step())
        {
            thread::yield_now();
        }
    }
    // EOF/cancellation must not leave a final synchronized frame hidden.
    let expired = engine.lock().is_ok_and(|mut terminal| {
        let Some(deadline) = terminal.output_deadline() else {
            return false;
        };
        terminal.expire_output(deadline)
    });
    if expired {
        content_revision.fetch_add(1, Ordering::AcqRel);
        let _ = data_pending.swap(true, Ordering::AcqRel);
        let _ = app_tx.send(AppEvent::PtyData(id));
    }
    let _ = app_tx.send(AppEvent::PtyIoClosed(id));
}

fn drain_input(input: &mpsc::Receiver<QueuedInput>, pending: &mut VecDeque<PendingWrite>) {
    // Admission caps the whole channel + pending queue at 4096 actions. Drain
    // at most that many per turn even if concurrent producers replenish it.
    for _ in 0..super::super::input::MAX_QUEUED_ACTIONS {
        let Ok(QueuedInput {
            action,
            reservation,
        }) = input.try_recv()
        else {
            break;
        };
        match action {
            InputAction::Bytes(bytes) => {
                if !bytes.is_empty() {
                    pending.push_back(PendingWrite::Bytes {
                        bytes,
                        offset: 0,
                        _reservation: Some(reservation),
                    });
                }
            }
            InputAction::Submit { paste, settle } => {
                if let Some(paste) = PendingWrite::bytes(paste) {
                    pending.push_back(paste);
                }
                pending.push_back(PendingWrite::SubmitDelay {
                    settle,
                    deadline: None,
                    reservation: Some(reservation),
                });
            }
        }
    }
}

fn arm_or_finish_submit_delay(pending: &mut VecDeque<PendingWrite>, now: Instant) {
    let Some(PendingWrite::SubmitDelay {
        settle, deadline, ..
    }) = pending.front_mut()
    else {
        return;
    };
    let due = *deadline.get_or_insert_with(|| now + *settle);
    if now >= due {
        let Some(PendingWrite::SubmitDelay { reservation, .. }) = pending.pop_front() else {
            unreachable!()
        };
        pending.push_front(PendingWrite::Bytes {
            bytes: vec![b'\r'],
            offset: 0,
            _reservation: reservation,
        });
    }
}

fn poll_timeout(
    pending: &VecDeque<PendingWrite>,
    history_compaction_deadline: Option<Instant>,
    output_deadline: Option<Instant>,
    now: Instant,
) -> libc::c_int {
    let input_timeout = match pending.front() {
        Some(PendingWrite::SubmitDelay {
            deadline: Some(deadline),
            ..
        }) => deadline
            .saturating_duration_since(now)
            .as_millis()
            .max(1)
            .min(libc::c_int::MAX as u128) as libc::c_int,
        Some(PendingWrite::SubmitDelay { deadline: None, .. }) => 0,
        Some(PendingWrite::Bytes { .. }) => -1,
        None => -1,
    };
    let history_timeout = history_compaction_deadline.map_or(-1, |deadline| {
        deadline
            .saturating_duration_since(now)
            .as_millis()
            .max(1)
            .min(libc::c_int::MAX as u128) as libc::c_int
    });
    let output_timeout = output_deadline.map_or(-1, |deadline| {
        deadline
            .saturating_duration_since(now)
            .as_millis()
            .max(1)
            .min(libc::c_int::MAX as u128) as libc::c_int
    });
    [input_timeout, history_timeout, output_timeout]
        .into_iter()
        .filter(|timeout| *timeout >= 0)
        .min()
        .unwrap_or(-1)
}

fn write_pending(fd: RawFd, pending: &mut VecDeque<PendingWrite>) -> io::Result<()> {
    let mut budget = IO_BUDGET;
    while budget > 0 {
        let Some(PendingWrite::Bytes { bytes, offset, .. }) = pending.front_mut() else {
            break;
        };
        let remaining = &bytes[*offset..];
        let count =
            unsafe { libc::write(fd, remaining.as_ptr().cast(), remaining.len().min(budget)) };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if error.kind() == io::ErrorKind::WouldBlock {
                return Ok(());
            }
            return Err(error);
        }
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "PTY write returned zero",
            ));
        }
        *offset += count as usize;
        budget -= count as usize;
        if *offset == bytes.len() {
            pending.pop_front();
            arm_or_finish_submit_delay(pending, Instant::now());
        }
    }
    Ok(())
}

enum ReadState {
    Data,
    WouldBlock,
    Eof,
}

#[allow(clippy::too_many_arguments)]
fn read_available(
    fd: RawFd,
    buffer: &mut [u8],
    resume_scratch: &mut Vec<u8>,
    engine: &Arc<Mutex<dyn VtEngine>>,
    content_revision: &AtomicU64,
    resume: &Mutex<crate::terminal::program_resume::ProgramResume>,
    resume_pending: &AtomicBool,
) -> io::Result<(ReadState, bool)> {
    let mut budget = IO_BUDGET;
    let mut read_any = false;
    let mut advanced_any = false;
    let mut state = ReadState::Data;
    resume_scratch.clear();
    // One actor exclusively advances this engine. Hold its lock across the
    // bounded nonblocking drain so a burst does not pay one mutex round trip
    // and one revision update per kernel read, then release it before taking
    // the resume mutex.
    let mut terminal = engine.lock().ok();
    while budget > 0 {
        let count = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len().min(budget)) };
        if count == 0 {
            state = if read_any {
                ReadState::Data
            } else {
                ReadState::Eof
            };
            break;
        }
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if error.kind() == io::ErrorKind::WouldBlock {
                state = if read_any {
                    ReadState::Data
                } else {
                    ReadState::WouldBlock
                };
                break;
            }
            if read_any {
                break;
            }
            return Err(error);
        }
        let count = count as usize;
        if let Some(terminal) = terminal.as_deref_mut() {
            terminal.advance(&buffer[..count]);
            advanced_any = true;
        }
        resume_scratch.extend_from_slice(&buffer[..count]);
        read_any = true;
        budget -= count;
    }
    if advanced_any {
        content_revision.fetch_add(1, Ordering::Release);
    }
    drop(terminal);
    let resume_wake = !resume_scratch.is_empty()
        && crate::terminal::program_resume::ingest_and_arm(resume, resume_pending, resume_scratch);
    Ok((state, resume_wake))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_writer_keeps_input_bounded_and_cancellation_releases_it() {
        use super::super::super::input::{InputSender, MAX_QUEUED_BYTES};
        let (writer, _unread_peer) = std::os::unix::net::UnixStream::pair().unwrap();
        writer.set_nonblocking(true).unwrap();
        let (tx, rx) = InputSender::channel();
        tx.send(InputAction::Bytes(vec![b'x'; MAX_QUEUED_BYTES]))
            .unwrap();
        let mut pending = VecDeque::new();
        drain_input(&rx, &mut pending);
        for _ in 0..256 {
            write_pending(writer.as_raw_fd(), &mut pending).unwrap();
            assert!(tx.send(InputAction::Bytes(vec![1])).is_err());
        }
        assert_eq!(pending.len(), 1);
        pending.clear();
        tx.send(InputAction::Bytes(vec![1])).unwrap();
    }

    #[test]
    fn pending_submit_retains_admission_until_enter_or_cancellation() {
        use super::super::super::input::{InputSender, MAX_QUEUED_BYTES};
        let (tx, rx) = InputSender::channel();
        tx.send(InputAction::Submit {
            paste: vec![b'x'; MAX_QUEUED_BYTES - 1],
            settle: Duration::ZERO,
        })
        .unwrap();
        let mut pending = VecDeque::new();
        drain_input(&rx, &mut pending);
        assert!(tx.send(InputAction::Bytes(vec![1])).is_err());
        // Completing the paste is not completion of its queued submission.
        pending.pop_front();
        arm_or_finish_submit_delay(&mut pending, Instant::now());
        assert!(tx.send(InputAction::Bytes(vec![1])).is_err());
        assert!(
            matches!(pending.front(), Some(PendingWrite::Bytes { bytes, .. }) if bytes == b"\r")
        );
        pending.clear(); // Same RAII release used by write completion/cancellation.
        tx.send(InputAction::Bytes(vec![1])).unwrap();
    }

    #[test]
    fn submit_delay_preserves_fifo_order() {
        let mut pending = VecDeque::new();
        pending.push_back(PendingWrite::Bytes {
            bytes: b"prompt".to_vec(),
            offset: 0,
            _reservation: None,
        });
        pending.push_back(PendingWrite::SubmitDelay {
            settle: Duration::from_millis(10),
            deadline: None,
            reservation: None,
        });
        pending.push_back(PendingWrite::Bytes {
            bytes: b"later".to_vec(),
            offset: 0,
            _reservation: None,
        });
        assert!(matches!(pending.front(), Some(PendingWrite::Bytes { .. })));
        pending.pop_front();
        let start = Instant::now();
        arm_or_finish_submit_delay(&mut pending, start);
        assert!(matches!(
            pending.front(),
            Some(PendingWrite::SubmitDelay { .. })
        ));
        arm_or_finish_submit_delay(&mut pending, start + Duration::from_millis(11));
        assert!(matches!(
            pending.front(),
            Some(PendingWrite::Bytes { bytes, .. }) if bytes == b"\r"
        ));
    }

    #[test]
    fn history_maintenance_deadline_only_arms_poll_while_pending() {
        let pending = VecDeque::new();
        let now = Instant::now();
        assert_eq!(poll_timeout(&pending, None, None, now), -1);
        assert_eq!(
            poll_timeout(&pending, Some(now + HISTORY_COMPACTION_QUIET), None, now),
            HISTORY_COMPACTION_QUIET.as_millis() as libc::c_int
        );
        assert_eq!(
            poll_timeout(&pending, None, Some(now + Duration::from_millis(150)), now),
            150
        );
    }

    #[test]
    fn zero_delay_submit_writes_paste_enter_and_following_bytes_in_order() {
        let mut sockets = [-1; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sockets.as_mut_ptr()) },
            0
        );
        // SAFETY: socketpair returned two distinct owned descriptors.
        let writer = unsafe { OwnedFd::from_raw_fd(sockets[0]) };
        let reader = unsafe { OwnedFd::from_raw_fd(sockets[1]) };
        set_nonblocking_cloexec(writer.as_raw_fd()).unwrap();

        let mut pending = VecDeque::from([
            PendingWrite::Bytes {
                bytes: b"prompt".to_vec(),
                offset: 0,
                _reservation: None,
            },
            PendingWrite::SubmitDelay {
                settle: Duration::ZERO,
                deadline: None,
                reservation: None,
            },
            PendingWrite::Bytes {
                bytes: b"later".to_vec(),
                offset: 0,
                _reservation: None,
            },
        ]);
        write_pending(writer.as_raw_fd(), &mut pending).unwrap();
        assert!(pending.is_empty());

        let mut bytes = [0u8; 32];
        let count =
            unsafe { libc::read(reader.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        assert_eq!(&bytes[..count as usize], b"prompt\rlater");
    }
}
