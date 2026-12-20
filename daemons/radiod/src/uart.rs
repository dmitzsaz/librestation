use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const DEVICE: &str = "/dev/ttyS2";

pub struct Uart {
    pub file: File,
    saved: libc::termios,
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Uart {
    pub fn open() -> io::Result<Self> {
        // Stock Quasar doesn't necessarily take an advisory lock.
        for process in fs::read_dir("/proc")?.flatten() {
            if process
                .file_name()
                .to_string_lossy()
                .parse::<u32>()
                .is_err()
            {
                continue;
            }
            let Ok(entries) = fs::read_dir(process.path().join("fd")) else {
                continue;
            };
            for entry in entries.flatten() {
                if fs::read_link(entry.path()).is_ok_and(|p| p == Path::new(DEVICE)) {
                    return Err(io::Error::other(format!(
                        "{DEVICE} already open by {:?}",
                        process.path()
                    )));
                }
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(DEVICE)?;
        let fd = file.as_raw_fd();
        // SAFETY: fd is live and tcgetattr initializes saved before use.
        unsafe {
            check(libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB))?;
            let mut saved = std::mem::MaybeUninit::uninit();
            check(libc::tcgetattr(fd, saved.as_mut_ptr()))?;
            let saved = saved.assume_init();
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            raw.c_cflag &= !(libc::CRTSCTS | libc::CSTOPB);
            raw.c_cflag |= libc::CLOCAL | libc::CREAD;
            raw.c_iflag &= !(libc::IXON | libc::IXOFF | libc::IXANY);
            raw.c_cc[libc::VMIN] = 0;
            raw.c_cc[libc::VTIME] = 10; // one second per partial frame
            check(libc::cfsetspeed(&mut raw, libc::B115200))?;
            check(libc::tcsetattr(fd, libc::TCSAFLUSH, &raw))?;
            Ok(Self { file, saved })
        }
    }
}

impl Drop for Uart {
    fn drop(&mut self) {
        // SAFETY: the File remains open until after drop returns.
        unsafe { libc::tcsetattr(self.file.as_raw_fd(), libc::TCSANOW, &self.saved) };
    }
}
