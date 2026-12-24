//! One running StreamGG per user. A second launch (a double click, or on Windows a `streamgg://`
//! link, which Windows opens by starting the app with the URL as its argument) hands its arguments
//! to the running instance and exits; the running one comes forward.
//!
//! The first instance holds a lock on `instance.lock` in the local app data folder for as long as
//! it runs, and listens on a loopback port. It writes the port and a random token to
//! `instance.port`, readable by this user only (mode 0600 on macOS; on Windows the local app data
//! folder is the user's own). A launch that cannot take the lock reads that file, connects, sends
//! the token and then its arguments, one per line, and exits. A loopback port is open to every
//! process and to web pages, so a peer that does not send the token first is closed without
//! anything happening. What a launch with the token sends is still untrusted input: it is read
//! with a size limit and a deadline and handed to `services::deep_link`, which drops it.

use std::fs::{File, TryLockError};
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::channel::mpsc::UnboundedSender;
use gpui::{App, Global};

use crate::services::deep_link::Arrival;

const LOCK: &str = "instance.lock";
const PORT: &str = "instance.port";
/// More than any launch's arguments; a peer that sends more is cut off there.
const MAX_MESSAGE: u64 = 64 * 1024;
/// How long one peer may take to send everything. A peer that stays silent holds only its own
/// connection, for this long.
const DEADLINE: Duration = Duration::from_secs(2);
/// Peers read at once; more are closed at once, so a flood of connections costs no threads.
const MAX_PEERS: usize = 16;

/// This process is the running instance. Dropping it releases the lock, so [`Instance::serve`]
/// keeps it in the app.
pub struct Instance {
    _lock: Option<File>,
    /// The port later launches connect to, and the token they must send first.
    listener: Option<(TcpListener, String)>,
}

/// Takes the instance lock, or hands this launch's arguments to the instance that holds it.
/// `None`: another instance runs and has the arguments, so this process should exit now.
/// Anything that stops the check (no data folder, a file system without locks) lets this
/// process run, as before there was a check.
pub fn claim() -> Option<Instance> {
    let Some(dir) = super::paths::app_local_data_dir() else {
        return Some(Instance::alone());
    };
    match claim_in(&dir) {
        Ok(Claim::First(instance)) => Some(instance),
        Ok(Claim::Handed) => None,
        Err(error) => {
            log::warn!("a second StreamGG cannot be told from this one: {error}");
            Some(Instance::alone())
        }
    }
}

enum Claim {
    First(Instance),
    Handed,
}

fn claim_in(dir: &Path) -> std::io::Result<Claim> {
    std::fs::create_dir_all(dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            hand_over(&dir.join(PORT), std::env::args().skip(1));
            return Ok(Claim::Handed);
        }
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let token = new_token()?;
    write_private(
        &dir.join(PORT),
        &format!("{}\n{token}\n", listener.local_addr()?.port()),
    )?;
    Ok(Claim::First(Instance {
        _lock: Some(lock),
        listener: Some((listener, token)),
    }))
}

/// 32 random bytes as hex.
fn new_token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Writes `contents` to a new file at `path` that only this user can read. A file left by an
/// earlier run (perhaps with wider permissions) is removed first.
fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(contents.as_bytes())
}

/// Sends `args` to the running instance. It may still be starting and not have written its port
/// yet, so this tries for about two seconds; then the arguments are dropped, and this launch still
/// exits, because an instance runs.
fn hand_over(port_file: &Path, args: impl Iterator<Item = String>) {
    let args: String = args.map(|arg| arg + "\n").collect();
    for _ in 0..20 {
        let file = std::fs::read_to_string(port_file).unwrap_or_default();
        let mut lines = file.lines();
        let port = lines
            .next()
            .and_then(|port| port.trim().parse::<u16>().ok());
        let token = lines.next().unwrap_or_default();
        let sent = port.is_some_and(|port| {
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            let message = format!("{token}\n{args}");
            TcpStream::connect_timeout(&address, Duration::from_millis(500))
                .and_then(|mut stream| stream.write_all(message.as_bytes()))
                .is_ok()
        });
        if sent {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Instance {
    fn alone() -> Self {
        Self {
            _lock: None,
            listener: None,
        }
    }

    /// Passes what each later launch sends, its arguments, to `launches` from a background
    /// thread, and keeps the lock for as long as the app runs. Call it once the app runs.
    pub fn serve(mut self, launches: UnboundedSender<Arrival>, cx: &mut App) {
        if let Some((listener, token)) = self.listener.take() {
            accept(listener, token, launches);
        }
        cx.set_global(self);
    }
}

impl Global for Instance {}

/// Reads each peer on a thread of its own, so a slow or silent one does not hold up the next.
fn accept(listener: TcpListener, token: String, launches: UnboundedSender<Arrival>) {
    let token = Arc::new(token);
    let reading = Arc::new(AtomicUsize::new(0));
    let accept = move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            if reading.fetch_add(1, Ordering::AcqRel) >= MAX_PEERS {
                reading.fetch_sub(1, Ordering::AcqRel);
                continue;
            }
            // The UI is gone: nobody is left to tell.
            if launches.is_closed() {
                return;
            }
            let (token, done, launches) = (token.clone(), reading.clone(), launches.clone());
            let peer = move || {
                if let Some(args) = read_args(stream, &token) {
                    let _ = launches.unbounded_send(Arrival::Launch(args));
                }
                done.fetch_sub(1, Ordering::AcqRel);
            };
            if std::thread::Builder::new()
                .name("single-instance-peer".into())
                .spawn(peer)
                .is_err()
            {
                reading.fetch_sub(1, Ordering::AcqRel);
            }
        }
    };
    if let Err(error) = std::thread::Builder::new()
        .name("single-instance".into())
        .spawn(accept)
    {
        log::warn!("later launches will not reach this StreamGG: {error}");
    }
}

/// The arguments one peer sent, up to [`MAX_MESSAGE`] bytes and [`DEADLINE`]. `None` when its
/// first line is not `token`: it is not a launch of this user's StreamGG.
fn read_args(mut stream: TcpStream, token: &str) -> Option<Vec<String>> {
    let deadline = Instant::now() + DEADLINE;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    while (bytes.len() as u64) < MAX_MESSAGE {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            break;
        }
        let room = (MAX_MESSAGE as usize - bytes.len()).min(chunk.len());
        match stream.read(&mut chunk[..room]) {
            Ok(0) | Err(_) => break,
            Ok(read) => bytes.extend_from_slice(&chunk[..read]),
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if !same(lines.next()?.as_bytes(), token.as_bytes()) {
        return None;
    }
    Some(
        lines
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Compares without stopping at the first difference, so the time taken tells nothing.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// Where the lock lives, for the tests.
#[cfg(test)]
fn dir_for_test(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("streamgg-instance-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[cfg(test)]
mod tests {
    use futures::StreamExt as _;

    use super::*;

    /// The first instance, listening as `serve` makes it, with its launches.
    fn first(dir: &Path) -> (Instance, futures::channel::mpsc::UnboundedReceiver<Arrival>) {
        let Ok(Claim::First(mut first)) = claim_in(dir) else {
            panic!("the first claim takes the lock");
        };
        let (sender, launches) = futures::channel::mpsc::unbounded();
        let (listener, token) = first.listener.take().expect("the first instance listens");
        accept(listener, token, sender);
        (first, launches)
    }

    fn launch(args: &[&str]) -> Arrival {
        Arrival::Launch(args.iter().map(|arg| arg.to_string()).collect())
    }

    #[test]
    fn a_second_launch_hands_its_arguments_to_the_first() {
        let dir = dir_for_test("handover");
        let (first, mut launches) = first(&dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.join(PORT))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "only this user reads the token");
        }

        // `try_lock` is per open file, so a second open in this process stands for a second process.
        assert!(matches!(claim_in(&dir), Ok(Claim::Handed)));
        hand_over(
            &dir.join(PORT),
            ["streamgg://auth/x".to_owned(), "--flag".to_owned()].into_iter(),
        );
        // The claim above sent this test's own arguments too; peers are read in parallel.
        let received =
            futures::executor::block_on(async { [launches.next().await, launches.next().await] });
        assert!(received.contains(&Some(launch(&["streamgg://auth/x", "--flag"]))));

        drop(first);
        assert!(
            matches!(claim_in(&dir), Ok(Claim::First(_))),
            "the lock is free once the first instance is gone"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_peer_without_the_token_is_closed_without_acting() {
        let dir = dir_for_test("token");
        let (_first, mut launches) = first(&dir);
        let file = std::fs::read_to_string(dir.join(PORT)).unwrap();
        let port: u16 = file.lines().next().unwrap().parse().unwrap();
        for message in ["streamgg://x\n", "not-the-token\nstreamgg://x\n", "\n"] {
            let mut peer = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            peer.write_all(message.as_bytes()).unwrap();
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            // The instance closes the connection once it has read and dropped the message.
            let mut rest = Vec::new();
            let _ = peer.read_to_end(&mut rest);
        }
        hand_over(&dir.join(PORT), ["streamgg://real".to_owned()].into_iter());
        let received = futures::executor::block_on(launches.next());
        assert_eq!(received, Some(launch(&["streamgg://real"])));
        assert!(launches.try_recv().is_err(), "nothing else arrived");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_silent_peer_does_not_hold_up_a_launch() {
        let dir = dir_for_test("silent");
        let (_first, mut launches) = first(&dir);
        let file = std::fs::read_to_string(dir.join(PORT)).unwrap();
        let port: u16 = file.lines().next().unwrap().parse().unwrap();
        let _silent = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let started = Instant::now();
        hand_over(&dir.join(PORT), ["streamgg://real".to_owned()].into_iter());
        let received = futures::executor::block_on(launches.next());
        assert_eq!(received, Some(launch(&["streamgg://real"])));
        assert!(started.elapsed() < DEADLINE / 2, "{:?}", started.elapsed());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_peer_cannot_send_more_than_the_limit() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let writer = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(address).unwrap();
            let _ = stream.write_all(b"token\n");
            let line = vec![b'a'; 1024];
            for _ in 0..100 {
                if stream.write_all(&line).is_err() {
                    break;
                }
            }
        });
        let (stream, _) = listener.accept().unwrap();
        let args = read_args(stream, "token").unwrap();
        assert_eq!(
            args.concat().len() as u64,
            MAX_MESSAGE - b"token\n".len() as u64
        );
        let _ = writer.join();
    }
}
