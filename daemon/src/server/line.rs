//! What a connection runs on: a socket, plain or with TLS, read by one thread while another writes.

use super::lock;
use rustls::ClientConnection;
use rustls::pki_types::ServerName;
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// To the server every connection is a client's WebSocket after its handshake, whatever is around it.
pub trait Transport: Send + Sync {
    /// A client's frames, as bytes. 0: it ended, or `quit` was called.
    fn read(&self, buf: &mut [u8]) -> Result<usize>;
    /// One whole frame.
    fn write(&self, frame: &[u8]) -> Result<()>;
    /// Reads nothing more, now or later. What is written still goes out.
    fn quit(&self);
    /// Ends it at once, both ways.
    fn shut(&self);
    /// The socket, when the program at its other end may be asked for.
    fn direct(&self) -> Option<&TcpStream> {
        None
    }
}

struct Tls {
    conn: Mutex<ClientConnection>,
    /// came from the socket, not looked at yet
    raw: Mutex<(Vec<u8>, usize)>,
}

pub struct Line {
    tcp: TcpStream,
    tls: Option<Tls>,
    /// held while something is sent, so nothing gets in between
    sending: Mutex<()>,
    /// came with the handshake
    early: Mutex<Vec<u8>>,
    quit: AtomicBool,
    /// true: it ends as with `quit`, together with every other line that has this one
    over: Option<Arc<AtomicBool>>,
    /// a read later than this fails
    until: Mutex<Option<Instant>>,
}

impl Line {
    /// `max`: for one write, and for all reads until `until` says otherwise.
    pub fn new(tcp: TcpStream, max: Duration) -> Result<Line> {
        tcp.set_nonblocking(false)?;
        tcp.set_write_timeout(Some(max))?;
        tcp.set_nodelay(true)?;
        Ok(Line {
            tcp,
            tls: None,
            sending: Mutex::new(()),
            early: Mutex::default(),
            quit: AtomicBool::new(false),
            over: None,
            until: Mutex::new(Some(Instant::now() + max)),
        })
    }

    /// Ends it, too, once `over` is true.
    pub fn with(mut self, over: Arc<AtomicBool>) -> Line {
        self.over = Some(over);
        self
    }

    /// TLS from here on, with the server that has a certificate for `name`.
    pub fn secure(
        mut self,
        how: Arc<rustls::ClientConfig>,
        name: ServerName<'static>,
    ) -> Result<Line> {
        let mut conn = ClientConnection::new(how, name).map_err(Error::other)?;
        // what waits is bounded by who writes, one frame at a time
        conn.set_buffer_limit(None);
        let mut buf = [0; 4096];
        while conn.is_handshaking() {
            if conn.wants_write() {
                conn.write_tls(&mut &self.tcp)?;
                continue;
            }
            let n = self.raw(&mut buf)?;
            if n == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            let mut got = &buf[..n];
            while !got.is_empty() {
                conn.read_tls(&mut got)?;
                conn.process_new_packets().map_err(Error::other)?;
            }
        }
        let tls = Tls {
            conn: Mutex::new(conn),
            raw: Mutex::default(),
        };
        self.tls = Some(tls);
        // the end of the handshake
        self.send(&[])?;
        Ok(self)
    }

    /// When a read fails. None: never.
    pub fn until(&self, when: Option<Instant>) {
        *lock(&self.until) = when;
    }

    /// Puts back what was read too early.
    pub fn unread(&self, early: Vec<u8>) {
        *lock(&self.early) = early;
    }

    /// Read from the socket. On Windows a read doesn't end when this side closes the connection, so it's looked at in
    /// between.
    fn raw(&self, buf: &mut [u8]) -> Result<usize> {
        const LOOK: Duration = Duration::from_millis(250);
        let mut there = false;
        loop {
            let over = |o: &Arc<AtomicBool>| o.load(Ordering::SeqCst);
            if self.quit.load(Ordering::SeqCst) || self.over.as_ref().is_some_and(over) {
                return Ok(0);
            }
            if there {
                return (&self.tcp).read(buf);
            }
            let until = *lock(&self.until);
            let left = until.map_or(LOOK, |u| u.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            // rounded up: 0 would be no wait at all
            there = readable(&self.tcp, left.min(LOOK).as_millis() as i32 + 1)?;
        }
    }

    fn receive(&self, buf: &mut [u8]) -> Result<usize> {
        {
            let mut early = lock(&self.early);
            if !early.is_empty() {
                let n = buf.len().min(early.len());
                buf[..n].copy_from_slice(&early[..n]);
                early.drain(..n);
                return Ok(n);
            }
        }
        let Some(tls) = &self.tls else {
            return self.raw(buf);
        };
        let mut raw = lock(&tls.raw);
        let (bytes, at) = &mut *raw;
        loop {
            {
                let mut conn = lock(&tls.conn);
                match conn.reader().read(buf) {
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    done => return done,
                }
                if *at < bytes.len() {
                    // a piece at a time: it takes no more while something waits to be read
                    let mut got = &bytes[*at..];
                    *at += conn.read_tls(&mut got)?;
                    conn.process_new_packets().map_err(Error::other)?;
                    continue;
                }
            }
            bytes.resize(16 * 1024, 0);
            let n = self.raw(bytes);
            bytes.truncate(*n.as_ref().unwrap_or(&0));
            *at = 0;
            if n? == 0 {
                return Ok(0);
            }
        }
    }

    fn send(&self, data: &[u8]) -> Result<()> {
        let _order = lock(&self.sending);
        let Some(tls) = &self.tls else {
            return (&self.tcp).write_all(data);
        };
        let mut out = vec![];
        {
            let mut conn = lock(&tls.conn);
            conn.writer().write_all(data)?;
            while conn.wants_write() {
                conn.write_tls(&mut out)?;
            }
        }
        // the reader goes on meanwhile
        (&self.tcp).write_all(&out)
    }
}

impl Transport for Line {
    fn read(&self, buf: &mut [u8]) -> Result<usize> {
        self.receive(buf)
    }
    fn write(&self, frame: &[u8]) -> Result<()> {
        self.send(frame)
    }
    fn quit(&self) {
        self.quit.store(true, Ordering::SeqCst);
    }
    fn shut(&self) {
        self.quit();
        let _ = self.tcp.shutdown(Shutdown::Both);
    }
    fn direct(&self) -> Option<&TcpStream> {
        Some(&self.tcp)
    }
}

/// Reads a line somebody else also has.
pub struct Reads(pub Arc<Line>);

impl Read for Reads {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.0.receive(buf)
    }
}

impl Read for &Line {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.receive(buf)
    }
}

impl Write for &Line {
    fn write(&mut self, data: &[u8]) -> Result<usize> {
        self.send(data).map(|()| data.len())
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Waits until there is something to read, or the connection's end. False: not within `ms`.
#[cfg(windows)]
fn readable(s: &TcpStream, ms: i32) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{POLLRDNORM, WSAPOLLFD, WSAPoll};
    let mut p = WSAPOLLFD {
        fd: s.as_raw_socket() as usize,
        events: POLLRDNORM,
        revents: 0,
    };
    // SAFETY: one entry, as said; the socket is open as long as `s`
    match unsafe { WSAPoll(&mut p, 1, ms) } {
        n if n < 0 => Err(std::io::Error::last_os_error()),
        n => Ok(n > 0),
    }
}

#[cfg(unix)]
fn readable(s: &TcpStream, ms: i32) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut p = libc::pollfd {
        fd: s.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one entry, as said; the socket is open as long as `s`
    match unsafe { libc::poll(&mut p, 1, ms) } {
        n if n < 0 => match std::io::Error::last_os_error() {
            e if e.kind() == std::io::ErrorKind::Interrupted => Ok(false),
            e => Err(e),
        },
        n => Ok(n > 0),
    }
}
