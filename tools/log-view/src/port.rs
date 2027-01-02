//! Opens a log so that nothing can go back to the node.

use std::fs::File;
use std::io;

use rustix::fs::{Mode, OFlags, open as open_file};
use rustix::termios::{ControlModes, OptionalActions, isatty, tcgetattr, tcsetattr};

/// Whether it is a port, and the file.
///
/// It is opened only for reading. That is not enough for a port: unless told otherwise, the
/// computer sends everything that it receives back as an echo, and the node would take its own log
/// for commands.
pub fn open(path: &str) -> io::Result<(bool, File)> {
    let flags = OFlags::RDONLY | OFlags::NOCTTY | OFlags::CLOEXEC;
    let file = open_file(path, flags, Mode::empty())?;
    let is_port = isatty(&file);
    if is_port {
        let mut settings = tcgetattr(&file)?;
        settings.make_raw();
        // Leaves the control lines alone when the port is closed: they can restart the chip.
        settings.control_modes |= ControlModes::CLOCAL;
        settings.control_modes -= ControlModes::HUPCL;
        tcsetattr(&file, OptionalActions::Now, &settings)?;
    }
    Ok((is_port, File::from(file)))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::time::Duration;

    use rustix::fs::{fcntl_getfl, fcntl_setfl};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

    use super::*;

    #[test]
    fn nothing_goes_back_to_the_node() {
        let node = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&node).unwrap();
        unlockpt(&node).unwrap();
        let name = ptsname(&node, Vec::new()).unwrap();
        let (is_port, mut port) = open(name.to_str().unwrap()).unwrap();
        assert!(is_port);
        assert!(port.write(b"ver\r").is_err());

        let flags = fcntl_getfl(&node).unwrap();
        fcntl_setfl(&node, flags | OFlags::NONBLOCK).unwrap();
        let mut node = File::from(node);
        node.write_all(b"@1 5 event=damaged airtime_ms=1\r\n")
            .unwrap();
        let mut bytes = [0; 100];
        let count = port.read(&mut bytes).unwrap();
        assert_eq!(&bytes[..count], b"@1 5 event=damaged airtime_ms=1\r\n");

        std::thread::sleep(Duration::from_millis(100));
        let echo = node.read(&mut bytes);
        assert_eq!(echo.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }
}
