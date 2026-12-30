//! An app for the tests of apps in microVMs. It starts with its arguments, user and environment on
//! standard output. Each path does one thing, see `answer`.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn signal(number: i32, handler: usize) -> usize;
    fn write(file: i32, text: *const u8, size: usize) -> isize;
    fn _exit(code: i32) -> !;
}

extern "C" fn terminated(_: i32) {
    let text = b"got SIGTERM\n";
    unsafe {
        write(1, text.as_ptr(), text.len());
        _exit(0)
    }
}

const SIGTERM: i32 = 15;
const IGNORE: usize = 1;

fn about() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let mut lines: Vec<String> = std::env::vars()
        .map(|(name, value)| format!("env {name}={value}"))
        .collect();
    lines.sort();
    lines.extend(
        std::env::args()
            .skip(1)
            .map(|argument| format!("argument {argument}")),
    );
    lines.extend(
        status
            .lines()
            .filter(|line| line.starts_with("Uid:") || line.starts_with("Groups:"))
            .map(Into::into),
    );
    lines.push(format!(
        "directory {}",
        std::env::current_dir().unwrap().display()
    ));
    let home = std::env::var("HOME").unwrap() + "/file";
    lines.push(format!(
        "home {:?}",
        std::fs::write(&home, "x").and_then(|()| std::fs::read_to_string(&home))
    ));
    lines.join("\n") + "\n"
}

fn main() {
    unsafe { signal(SIGTERM, terminated as *const () as usize) };
    print!("{}", about());
    eprintln!("to standard error");
    if let Some(code) = std::env::args()
        .skip_while(|argument| argument != "--exit")
        .nth(1)
    {
        std::process::exit(code.parse().unwrap());
    }
    let port = std::env::var("PORT").unwrap().parse().unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || answer(stream));
    }
}

fn answer(mut stream: TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut head = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line.trim_end().is_empty() {
            break;
        }
        head.push(line.trim_end().to_owned());
    }
    let target = head[0].split(' ').nth(1).unwrap_or_default().to_owned();
    let (path, value) = target.split_once('?').unwrap_or((&target, ""));
    let number = || value.parse::<u64>().unwrap_or_default();
    let whole = |status: &str, body: &str| {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    match path {
        "/" => stream.write_all(whole("200 OK", "Hello from a microVM.\n").as_bytes()),
        "/about" => stream.write_all(whole("200 OK", &about()).as_bytes()),
        // Four events, half a second apart.
        "/stream" => {
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )?;
            for number in 1..=4 {
                stream.write_all(format!("data: {number}\n\n").as_bytes())?;
                std::thread::sleep(Duration::from_millis(500));
            }
            Ok(())
        }
        "/websocket" => websocket(&head, reader, stream),
        // Whether this port of localhost answers.
        "/reach" => {
            let reached = TcpStream::connect((Ipv4Addr::LOCALHOST, number() as u16));
            stream.write_all(whole("200 OK", &format!("{}\n", reached.is_ok())).as_bytes())
        }
        // What the proxy says to a request for this `host:port`, with the HTTP secret `STRIPE`.
        "/proxy" => {
            let mut proxy = TcpStream::connect((Ipv4Addr::LOCALHOST, 3128))?;
            let token = std::env::var("STRIPE").unwrap_or_default();
            write!(
                proxy,
                "GET http://{value}/ HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            )?;
            let mut said = String::new();
            proxy.read_to_string(&mut said)?;
            stream.write_all(whole("200 OK", &said).as_bytes())
        }
        // Holds a tunnel to this `host:port` open. Answers with what the proxy says.
        "/tunnel" => {
            let mut proxy = TcpStream::connect((Ipv4Addr::LOCALHOST, 3128))?;
            write!(proxy, "CONNECT {value} HTTP/1.1\r\nHost: {value}\r\n\r\n")?;
            let mut said = [0; 1024];
            let read = proxy.read(&mut said)?;
            proxy.write_all(b"through the tunnel")?;
            std::mem::forget(proxy);
            stream.write_all(whole("200 OK", &String::from_utf8_lossy(&said[..read])).as_bytes())
        }
        // What an ordinary client gets from this `host:port`, which knows of no proxy, and the address it used.
        "/client" => {
            let ask = || {
                let mut server = TcpStream::connect(value)?;
                server.set_read_timeout(Some(Duration::from_secs(20)))?;
                server.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")?;
                let mut said = String::new();
                server.read_to_string(&mut said)?;
                std::io::Result::Ok(format!("{} {said}", server.peer_addr()?.ip()))
            };
            let said = ask().unwrap_or_else(|error| format!("error: {error}\n"));
            stream.write_all(whole("200 OK", &said).as_bytes())
        }
        // This many bytes to standard output, as fast as it takes them.
        "/print" => {
            let line = [b"x".repeat(1023), b"\n".to_vec()].concat();
            for _ in 0..number() / 1024 {
                std::io::stdout().write_all(&line)?;
            }
            stream.write_all(whole("200 OK", "printed\n").as_bytes())
        }
        // For three seconds, this many lines of 100 bytes in each, one at a time. Answers with the
        // milliseconds that the slowest one took.
        "/log" => {
            let line = [b"x".repeat(99), b"\n".to_vec()].concat();
            let (started, mut slowest) = (Instant::now(), Duration::ZERO);
            for index in 0..number() * 3 {
                let due = Duration::from_secs_f64(index as f64 / number() as f64);
                std::thread::sleep(due.saturating_sub(started.elapsed()));
                let write = Instant::now();
                std::io::stdout().write_all(&line)?;
                slowest = slowest.max(write.elapsed());
            }
            stream.write_all(whole("200 OK", &format!("{}\n", slowest.as_millis())).as_bytes())
        }
        // Prints the secret of this name. Answers with the owner and the mode of its file and folder.
        "/secret" => {
            let path = std::env::var(format!("{value}_FILE")).unwrap();
            print!("secret: {}", std::fs::read_to_string(&path)?);
            std::io::stdout().flush()?;
            let owned = |path: &Path| {
                let meta = std::fs::metadata(path).unwrap();
                format!("{} {:o}\n", meta.uid(), meta.mode() & 0o7777)
            };
            let path = Path::new(&path);
            let answer = owned(path) + &owned(path.parent().unwrap());
            stream.write_all(whole("200 OK", &answer).as_bytes())
        }
        // This many MiB of memory.
        "/fill" => {
            let filled: Vec<Vec<u8>> = (0..number()).map(|_| vec![1; 1 << 20]).collect();
            stream.write_all(whole("200 OK", &format!("{}\n", filled.len())).as_bytes())
        }
        "/ignore-sigterm" => {
            unsafe { signal(SIGTERM, IGNORE) };
            stream.write_all(whole("200 OK", "ignored\n").as_bytes())
        }
        "/exit" => std::process::exit(number() as i32),
        "/hang" => loop {
            std::thread::park();
        },
        _ => stream.write_all(whole("404 Not Found", "not found\n").as_bytes()),
    }
}

/// Sends each frame back as it came, but without its mask. After a close it ends.
fn websocket(
    head: &[String],
    mut reader: BufReader<TcpStream>,
    mut stream: TcpStream,
) -> std::io::Result<()> {
    let key = head.iter().filter_map(|line| line.split_once(':'));
    let key = key
        .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
        .map(|(_, key)| key.trim());
    let accept = base64(&sha1(
        format!(
            "{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11",
            key.last().unwrap_or_default()
        )
        .as_bytes(),
    ));
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    )?;
    loop {
        let mut start = [0; 2];
        reader.read_exact(&mut start)?;
        let mut length = start[1] as usize & 127;
        let mut answer = vec![start[0], length as u8];
        if length == 126 {
            let mut long = [0; 2];
            reader.read_exact(&mut long)?;
            length = u16::from_be_bytes(long).into();
            answer.extend(long);
        } else if length == 127 {
            return Err(std::io::ErrorKind::Unsupported.into());
        }
        let mut mask = [0; 4];
        reader.read_exact(&mut mask)?;
        let mut data = vec![0; length];
        reader.read_exact(&mut data)?;
        answer.extend(
            data.iter()
                .zip(mask.iter().cycle())
                .map(|(byte, mask)| byte ^ mask),
        );
        stream.write_all(&answer)?;
        if start[0] & 15 == 8 {
            return Ok(());
        }
    }
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut message = data.to_vec();
    message.push(0x80);
    message.resize((message.len() + 8).next_multiple_of(64) - 8, 0);
    message.extend((data.len() as u64 * 8).to_be_bytes());
    let mut state: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    for block in message.chunks(64) {
        let mut words: Vec<u32> = block
            .chunks(4)
            .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
            .collect();
        for i in 16..80 {
            words
                .push((words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1));
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (i, word) in words.iter().enumerate() {
            let (mixed, constant) = match i / 20 {
                0 => ((b & c) | (!b & d), 0x5a827999),
                1 => (b ^ c ^ d, 0x6ed9eba1),
                2 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc_u32),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(mixed)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, next);
        }
        for (sum, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *sum = sum.wrapping_add(value);
        }
    }
    let mut hash = [0; 20];
    for (bytes, word) in hash.chunks_mut(4).zip(state) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    hash
}

fn base64(data: &[u8]) -> String {
    const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for part in data.chunks(3) {
        let bits = part
            .iter()
            .fold(0, |bits, byte| bits << 8 | u32::from(*byte))
            << (8 * (3 - part.len()));
        for i in 0..4 {
            text.push(if i <= part.len() {
                LETTERS[(bits >> (18 - 6 * i)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    text
}
