//! The local CLI owns the user's terminal. The VM only relays session bytes.
use std::io::{self, Error, Read};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    signal::unix::{SignalKind, signal},
};

// The CLI and runtime ship together. These numbers match the private
// protocol, including the stdout, stderr and status channels in the VM.
const STDIN: u8 = 0;
const STDOUT: u8 = 1;
const STDERR: u8 = 2;
const EXIT: u8 = 3;
const EOF: u8 = 4;
const RESIZE: u8 = 5;
const INTERRUPT: u8 = 6;
const ERROR: u8 = 7;

struct Raw(libc::termios);

impl Raw {
    fn enter() -> io::Result<Self> {
        // SAFETY: tcgetattr initializes the entire terminal state on success.
        let mut value = std::mem::MaybeUninit::uninit();
        if unsafe { libc::tcgetattr(0, value.as_mut_ptr()) } != 0 {
            return Err(Error::other(
                "exec -it requires a terminal on stdin. Use -i for pipes",
            ));
        }
        // SAFETY: the call above succeeded, and cfmakeraw only modifies our copy.
        let mut raw = unsafe { value.assume_init() };
        let original = Self(raw);
        unsafe { libc::cfmakeraw(&mut raw) };
        // SAFETY: raw is a valid termios from this descriptor.
        if unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw) } != 0 {
            return Err(Error::last_os_error());
        }
        Ok(original)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        // SAFETY: this restores the snapshot taken on the same descriptor.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.0) };
    }
}

pub(crate) fn dimensions() -> (u16, u16) {
    for fd in [0, 1] {
        let mut size = std::mem::MaybeUninit::<libc::winsize>::uninit();
        // SAFETY: TIOCGWINSZ writes one winsize on success.
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, size.as_mut_ptr()) } == 0 {
            let size = unsafe { size.assume_init() };
            if size.ws_row > 0 && size.ws_col > 0 {
                return (size.ws_row, size.ws_col);
            }
        }
    }
    (24, 80)
}

async fn input(
    mut socket: tokio::net::unix::WriteHalf<'_>,
    interactive: bool,
    tty: bool,
) -> io::Result<()> {
    let mut resize = signal(SignalKind::window_change())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let (send, mut recv) = tokio::sync::mpsc::channel(2);
    if interactive {
        // Blocking terminal reads cannot be cancelled. The CLI process owns
        // this thread so the async runtime can finish without waiting for input.
        std::thread::Builder::new().spawn(move || {
            let mut input = io::stdin().lock();
            let mut buf = [0; 16384];
            loop {
                match input.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if send.blocking_send(Ok(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = send.blocking_send(Err(e));
                        break;
                    }
                }
            }
        })?;
    } else {
        drop(send);
    }
    let mut open = true;
    loop {
        let (kind, bytes) = tokio::select! {
            _ = resize.recv(), if tty => {
                let (rows, cols) = dimensions();
                (RESIZE, [rows.to_be_bytes(), cols.to_be_bytes()].concat())
            }
            _ = interrupt.recv() => (INTERRUPT, vec![]),
            next = recv.recv(), if open => match next {
                Some(data) => (STDIN, data?),
                None => { open = false; (EOF, vec![]) }
            }
        };
        socket.write_u8(kind).await?;
        socket.write_u32(bytes.len() as u32).await?;
        socket.write_all(&bytes).await?;
    }
}

async fn output(mut socket: tokio::net::unix::ReadHalf<'_>) -> io::Result<u8> {
    let mut out = tokio::io::stdout();
    let mut err = tokio::io::stderr();
    let mut data = vec![0; 65536];
    loop {
        let kind = socket.read_u8().await?;
        let n = socket.read_u32().await? as usize;
        let bytes = data
            .get_mut(..n)
            .ok_or_else(|| Error::other("oversized exec reply"))?;
        socket.read_exact(bytes).await?;
        match kind {
            STDOUT => {
                out.write_all(bytes).await?;
                out.flush().await?;
            }
            STDERR => {
                err.write_all(bytes).await?;
                err.flush().await?;
            }
            EXIT if n == 1 => return Ok(bytes[0]),
            ERROR => return Err(Error::other(String::from_utf8_lossy(bytes).into_owned())),
            _ => return Err(Error::other("invalid exec reply")),
        }
    }
}

pub(crate) async fn run(mut socket: UnixStream, interactive: bool, tty: bool) -> io::Result<u8> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let _raw = (interactive && tty).then(Raw::enter).transpose()?;
    let (reader, writer) = socket.split();
    let output = output(reader);
    tokio::pin!(output);
    tokio::select! {
        biased;
        result = &mut output => result,
        _ = terminate.recv() => Ok(143),
        _ = hangup.recv() => Ok(129),
        result = input(writer, interactive, tty) => match result {
            Err(e) if matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset) => output.await,
            other => other.map(|()| unreachable!()),
        }
    }
}
