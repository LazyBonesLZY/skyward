use anyhow::{bail, Context, Result};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixListener;
use std::time::{Duration, Instant};

/// Where init says which descriptor holds the socket it made for the
/// recovery service.
const SOCKET_ENV: &str = "ANDROID_SOCKET_recovery";

/// How long a program that connected has to send its byte.
const READ_TIMEOUT: Duration = Duration::from_secs(1);

/// What a program asks of the recovery over its socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// adbd, for `adb reboot fastboot`.
    Fastboot,
    /// fastbootd, for `fastboot reboot recovery`.
    Recovery,
}

impl Request {
    fn parse(byte: u8) -> Result<Request> {
        Ok(match byte {
            b'f' => Request::Fastboot,
            b'r' => Request::Recovery,
            _ => bail!("the recovery socket got {byte:#04x}, which asks for nothing"),
        })
    }
}

/// The socket init makes for the recovery service: adbd and fastbootd each
/// connect and write one byte, to have the recovery go over to fastboot or
/// come back from it.
pub struct Control {
    listener: UnixListener,
}

impl Control {
    /// The socket init handed this process, listening; none when the
    /// process was not started by init as the recovery service.
    pub fn open() -> Result<Option<Control>> {
        let Ok(var) = std::env::var(SOCKET_ENV) else { return Ok(None) };
        let fd: RawFd = var.parse().with_context(|| format!("{SOCKET_ENV} is {var:?}"))?;
        // init binds the socket and leaves the listening to the service; the
        // phone's own programs the recovery starts are not to inherit it.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 || unsafe { libc::listen(fd, 4) } < 0 {
            return Err(io::Error::last_os_error()).context("listen on the recovery socket");
        }
        Control::over(unsafe { UnixListener::from_raw_fd(fd) }).map(Some)
    }

    fn over(listener: UnixListener) -> Result<Control> {
        listener.set_nonblocking(true).context("stop the recovery socket from blocking")?;
        Ok(Control { listener })
    }

    /// What to wait on for a program to connect.
    pub fn fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// The requests waiting, in the order the programs connected.
    /// Malformed, timed-out, or closed client connections are logged and
    /// skipped so a bad peer cannot crash the recovery loop.
    pub fn requests(&self) -> Result<Vec<Request>> {
        self.requests_with_timeout(READ_TIMEOUT)
    }

    fn requests_with_timeout(&self, timeout: Duration) -> Result<Vec<Request>> {
        let mut out = Vec::new();
        loop {
            let mut stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(out),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e).context("accept on the recovery socket"),
            };
            // Some systems hand on the listener's non-blocking mode.
            if let Err(e) = stream.set_nonblocking(false) {
                let _ = crate::kmsg(&format!("recovery socket: failed to set blocking mode: {e}"));
                continue;
            }
            let deadline = Instant::now() + timeout;
            let ready = loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let wait_ms = left.as_millis().min(i32::MAX as u128) as i32;
                let mut pfd = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                let n = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    let _ = crate::kmsg(&format!("recovery socket: poll failed: {e}"));
                    break false;
                }
                if n == 0 {
                    let _ = crate::kmsg(&format!(
                        "recovery socket: client sent nothing for {} ms, ignoring",
                        timeout.as_millis()
                    ));
                    break false;
                }
                break true;
            };
            if !ready {
                continue;
            }
            let mut byte = [0u8; 1];
            match read_one_byte(&mut stream, &mut byte) {
                Ok(()) => match Request::parse(byte[0]) {
                    Ok(req) => out.push(req),
                    Err(e) => {
                        let _ = crate::kmsg(&format!("recovery socket: ignoring bad request: {e:#}"));
                    }
                },
                Err(e) => {
                    let _ = crate::kmsg(&format!("recovery socket: client read failed, ignoring: {e}"));
                }
            }
        }
    }
}

fn read_one_byte(stream: &mut impl Read, buf: &mut [u8; 1]) -> io::Result<()> {
    loop {
        match stream.read_exact(buf) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;

    fn socket(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("skyward-{name}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn each_program_that_connects_asks_one_thing() {
        let path = socket("asks");
        let control = Control::over(UnixListener::bind(&path).unwrap()).unwrap();
        assert!(control.requests().unwrap().is_empty(), "no one has connected");
        for byte in *b"fr" {
            UnixStream::connect(&path).unwrap().write_all(&[byte]).unwrap();
        }
        assert_eq!(control.requests().unwrap(), vec![Request::Fastboot, Request::Recovery]);
        assert!(control.requests().unwrap().is_empty(), "each is taken once");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn malformed_eof_and_timed_out_clients_are_skipped_without_failing() {
        assert!(Request::parse(b'x').is_err());

        let path = socket("resilient");
        let control = Control::over(UnixListener::bind(&path).unwrap()).unwrap();

        // 1) Malformed byte
        UnixStream::connect(&path).unwrap().write_all(b"x").unwrap();
        // 2) Immediate EOF (connect and drop without sending)
        drop(UnixStream::connect(&path).unwrap());
        // 3) Silent client that stays open past timeout
        let _silent = UnixStream::connect(&path).unwrap();
        // 4) Valid request queued behind the bad peers
        UnixStream::connect(&path).unwrap().write_all(b"f").unwrap();

        let got = control.requests_with_timeout(Duration::from_millis(40)).unwrap();
        assert_eq!(got, vec![Request::Fastboot]);
        std::fs::remove_file(&path).unwrap();
    }
}
