//! Test-only entry point. Never packaged with the sensor interpreter.
//! Host passes a real temporary file name and a listening loopback address.
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

fn denied<T>(result: io::Result<T>) {
    assert_eq!(result.err().unwrap().raw_os_error(), Some(1)); // EPERM from seccomp
}

fn main() {
    let mut request = String::new();
    io::stdin().take(4096).read_to_string(&mut request).unwrap();
    let (path, addr) = request.split_once('\n').unwrap();
    let addr: SocketAddr = addr.parse().unwrap();
    assert!(addr.ip().is_loopback());
    // First check isolation without the application filter.
    assert_eq!(
        File::open(path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        File::open("/var/run/docker.sock").unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    File::open("/worker").unwrap();
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    for (key, expected) in [
        ("CapEff:", "0000000000000000"),
        ("NoNewPrivs:", "1"),
        ("Seccomp:", "2"),
    ] {
        let value = status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap()
            .trim();
        assert_eq!(value, expected);
    }
    assert!(status
        .lines()
        .any(|l| l.starts_with("Uid:") && l.split_whitespace().skip(1).all(|x| x == "65532")));
    assert!(std::fs::read_to_string("/proc/self/mountinfo")
        .unwrap()
        .lines()
        .any(|l| {
            let mut fields = l.split_whitespace().skip(4);
            fields.next() == Some("/") && fields.next().unwrap().split(',').any(|o| o == "ro")
        }));
    // Docker Desktop can create dormant tunnel interfaces. Only loopback
    // may be up, and there must be no external routes.
    let interfaces = std::fs::read_to_string("/proc/net/dev").unwrap();
    let mut loopback = false;
    for line in interfaces.lines().skip(2) {
        let name = line.split_once(':').unwrap().0.trim();
        let flags = std::fs::read_to_string(format!("/sys/class/net/{name}/flags")).unwrap();
        let up = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).unwrap() & 1 != 0;
        assert_eq!(up, name == "lo", "{name}");
        loopback |= up;
    }
    assert!(loopback);
    assert_eq!(
        std::fs::read_to_string("/proc/net/route")
            .unwrap()
            .lines()
            .count(),
        1
    );
    if let Ok(routes) = std::fs::read_to_string("/proc/net/ipv6_route") {
        assert!(routes
            .lines()
            .all(|line| line.split_whitespace().last() == Some("lo")));
    }
    let external = "192.0.2.1:443".parse().unwrap(); // RFC 5737
    assert_eq!(
        TcpStream::connect_timeout(&external, Duration::from_millis(200))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NetworkUnreachable
    );
    assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err());

    // Apply the same filter that the real worker loads before reading stdin.
    loom_sensor::lock_down().unwrap();
    denied(File::open(path));
    denied(File::open("/worker")); // exists inside the image
    denied(OpenOptions::new().write(true).open(path));
    denied(File::create("/probe"));
    denied(TcpStream::connect_timeout(
        &addr,
        Duration::from_millis(200),
    ));
    denied(TcpStream::connect_timeout(
        &external,
        Duration::from_millis(200),
    ));
    io::stdout().write_all(b"P").unwrap();
}
