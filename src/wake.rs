use crate::Result;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fd::OwnedFd;
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use rustix::io::{self, Errno};
use std::path::Path;
use std::time::{Duration, Instant};

pub struct Wake {
    fd: OwnedFd,
    deadline: Option<Instant>,
}

impl Wake {
    pub fn new(paths: &[&Path], timeout: Option<Duration>) -> Result<Self> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        for path in paths {
            inotify::add_watch(
                &fd,
                *path,
                WatchFlags::MOVED_TO | WatchFlags::DELETE | WatchFlags::ONLYDIR,
            )?;
        }
        let deadline = timeout
            .map(|duration| {
                Instant::now()
                    .checked_add(duration)
                    .ok_or("timeout is too large")
            })
            .transpose()?;
        Ok(Self { fd, deadline })
    }

    pub fn wait(&self) -> Result<bool> {
        loop {
            let timeout = self
                .deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if timeout == Some(Duration::ZERO) {
                return Ok(false);
            }
            let timeout = timeout.map(|duration| Timespec {
                tv_sec: duration.as_secs() as i64,
                tv_nsec: duration.subsec_nanos().into(),
            });
            let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
            match poll(&mut fds, timeout.as_ref()) {
                Ok(0) => return Ok(false),
                Ok(_) => {
                    // The event is a wake-up signal. Callers rescan their data on every wake.
                    match io::read(&self.fd, &mut [0_u8; 16384]) {
                        Ok(_) | Err(Errno::AGAIN) => return Ok(true),
                        Err(Errno::INTR) => continue,
                        Err(err) => return Err(err.into()),
                    }
                }
                Err(Errno::INTR) => continue,
                Err(err) => return Err(err.into()),
            }
        }
    }
}
