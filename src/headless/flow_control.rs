//! Ctrl+S / Ctrl+Q flow control (XOFF / XON), independent of the display.
//!
//! With `IXON` set on a tty, Ctrl+S silently stops its output until Ctrl+Q,
//! which looks exactly like a hang. New terminals start without it unless the
//! `flow_control` setting is on. A program, or a remote host, can still turn it
//! on, and Oxterm cannot see that: [`PauseWatch`] infers it from the silence.

use std::os::fd::RawFd;
use std::time::{Duration, Instant};

/// Output this soon after Ctrl+S may have been under way already.
const IN_FLIGHT: Duration = Duration::from_millis(300);

/// Enable or disable Ctrl+S / Ctrl+Q on a tty. `ssh` copies the local modes to
/// the terminal it opens on the server, so this covers remote shells as well.
pub fn set_flow_control(fd: RawFd, enabled: bool) -> std::io::Result<()> {
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    if unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut termios = unsafe { termios.assume_init() };
    if enabled {
        termios.c_iflag |= libc::IXON;
    } else {
        termios.c_iflag &= !libc::IXON;
    }
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &termios) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Notices a terminal that went silent after Ctrl+S.
///
/// Ctrl+S alone proves nothing: editors use it to save. Only typing that gets
/// no output back afterwards suggests a pause.
#[derive(Debug, Default)]
pub struct PauseWatch {
    stopped_at: Option<Instant>,
}

impl PauseWatch {
    /// Ctrl+S was sent to the terminal.
    pub fn stop(&mut self, now: Instant) {
        self.stopped_at = Some(now);
    }

    /// Ctrl+Q was sent to the terminal.
    pub fn resume(&mut self) {
        self.stopped_at = None;
    }

    /// The terminal showed something, so it is not paused.
    pub fn output(&mut self, now: Instant) {
        if self
            .stopped_at
            .is_some_and(|at| now.saturating_duration_since(at) > IN_FLIGHT)
        {
            self.stopped_at = None;
        }
    }

    /// Whether nothing has contradicted a pause since Ctrl+S.
    pub fn suspected(&self) -> bool {
        self.stopped_at.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_after_ctrl_s_rules_out_a_pause() {
        let start = Instant::now();
        let mut watch = PauseWatch::default();
        assert!(!watch.suspected());
        watch.stop(start);
        // Bytes already on their way do not prove that the output goes on.
        watch.output(start + Duration::from_millis(100));
        assert!(watch.suspected());
        watch.output(start + Duration::from_millis(500));
        assert!(!watch.suspected());
    }

    #[test]
    fn ctrl_q_ends_the_suspicion() {
        let mut watch = PauseWatch::default();
        watch.stop(Instant::now());
        watch.resume();
        assert!(!watch.suspected());
    }

    #[test]
    fn flow_control_changes_only_ixon() {
        let (mut master, mut slave) = (0, 0);
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0);
        let modes = || {
            let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
            assert_eq!(unsafe { libc::tcgetattr(slave, termios.as_mut_ptr()) }, 0);
            let termios = unsafe { termios.assume_init() };
            (termios.c_iflag, termios.c_lflag)
        };
        set_flow_control(slave, true).unwrap();
        let on = modes();
        assert_ne!(on.0 & libc::IXON, 0);
        set_flow_control(slave, false).unwrap();
        assert_eq!(modes(), (on.0 & !libc::IXON, on.1));
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
        assert!(set_flow_control(-1, false).is_err());
    }
}
