//! A stdio-to-TCP bridge for tests: `dbento-test-bridge <host> <port> [--pid-file <path>]`.
//! Used as an SSH ProxyCommand so tests need no `nc` or `socat` on the host.
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (host, port, pid_file) = match args.as_slice() {
        [host, port] => (host, port, None),
        [host, port, flag, path] if flag == "--pid-file" => (host, port, Some(path)),
        _ => {
            eprintln!("usage: dbento-test-bridge <host> <port> [--pid-file <path>]");
            return ExitCode::from(2);
        }
    };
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
    // Client bytes go up on their own thread; closing stdin half-closes the socket so the
    // server sees the end while its reply still flows down.
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut upstream);
        let _ = upstream.shutdown(Shutdown::Write);
    });
    // Stdout is line-buffered and SSH bytes rarely end in a newline, so flush every chunk.
    let mut socket = socket;
    let mut out = std::io::stdout().lock();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match socket.read(&mut buf) {
            Ok(0) => return ExitCode::SUCCESS,
            Ok(n) => {
                if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
                    return ExitCode::SUCCESS;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                eprintln!("dbento-test-bridge: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
}
