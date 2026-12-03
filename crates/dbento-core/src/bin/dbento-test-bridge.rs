//! A stdio-to-TCP bridge for tests:
//! `dbento-test-bridge <host> <port> [--pid-file <path>] [--freeze <path>]`.
//! Used as an SSH ProxyCommand so tests need no `nc` or `socat` on the host. Once the
//! freeze file exists the bridge drops every byte and ignores EOF, like a wedged proxy.
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "usage: dbento-test-bridge <host> <port> [--pid-file <path>] [--freeze <path>]";

/// True once the freeze file named on the command line exists.
fn frozen(freeze: Option<&Path>) -> bool {
    freeze.is_some_and(Path::exists)
}

/// A frozen bridge never exits on its own; only a signal ends it.
fn park() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [host, port, flags @ ..] = args.as_slice() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let (mut pid_file, mut freeze) = (None, None);
    for pair in flags.chunks(2) {
        match pair {
            [flag, path] if flag == "--pid-file" => pid_file = Some(path),
            [flag, path] if flag == "--freeze" => freeze = Some(PathBuf::from(path)),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Ok(port) = port.parse::<u16>() else {
        eprintln!("dbento-test-bridge: bad port {port}");
        return ExitCode::from(2);
    };
    // Appending lets a test count how many bridges one config started.
    if let Some(path) = pid_file {
        let logged = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| writeln!(f, "{}", std::process::id()));
        if let Err(e) = logged {
            eprintln!("dbento-test-bridge: pid file {path}: {e}");
            return ExitCode::FAILURE;
        }
    }
    let socket = match TcpStream::connect((host.as_str(), port)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("dbento-test-bridge: connect {host}:{port}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut upstream = match socket.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("dbento-test-bridge: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Client bytes go up on their own thread, chunk by chunk so a freeze drops them; closing
    // stdin half-closes the socket so the server sees the end while its reply still flows down.
    let up_freeze = freeze.clone();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut buf = [0u8; 16 * 1024];
        loop {
            match input.read(&mut buf) {
                Ok(0) => break,
                Ok(_) if frozen(up_freeze.as_deref()) => {}
                Ok(n) => {
                    if upstream.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        if frozen(up_freeze.as_deref()) {
            park();
        }
        let _ = upstream.shutdown(Shutdown::Write);
    });
    // Stdout is line-buffered and SSH bytes rarely end in a newline, so flush every chunk.
    let mut socket = socket;
    let mut out = std::io::stdout().lock();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match socket.read(&mut buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            // Frozen: the end of the socket parks the bridge and any bytes are dropped.
            Ok(0) | Err(_) if frozen(freeze.as_deref()) => park(),
            Ok(_) if frozen(freeze.as_deref()) => {}
            Ok(0) => return ExitCode::SUCCESS,
            Ok(n) => {
                if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
                    return ExitCode::SUCCESS;
                }
            }
            Err(e) => {
                eprintln!("dbento-test-bridge: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
}
