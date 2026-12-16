//! Opt-in PostgreSQL v3 listener for trusted local processes. Each connection
//! owns a separate MVCC session. The listener never binds outside loopback.
mod codec;
mod metadata;
mod params;
mod query;

use crate::sql::Engine;
use anyhow::{bail, ensure, Context, Result};
use codec::{send, Payload};
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub struct Server {
    port: u16,
    active: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
}
impl Server {
    pub fn port(&self) -> u16 {
        self.port
    }
    pub fn connections(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }
    pub fn counter(&self) -> Arc<AtomicUsize> {
        self.active.clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(task) = self.listener.take() {
            task.thread().unpark();
            let _ = task.join();
        }
    }
}

struct ClientSlot(Arc<AtomicUsize>);
impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn listen(engine: Engine, port: u16) -> Result<Server> {
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .context("binding PostgreSQL loopback port")?;
    let port = socket.local_addr()?.port();
    socket.set_nonblocking(true)?;
    let active = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let count = active.clone();
    let closing = stop.clone();
    let listener = thread::Builder::new()
        .name("pg-accept".into())
        .spawn(move || {
            let mut workers: Vec<(TcpStream, JoinHandle<()>)> = Vec::new();
            while !closing.load(Ordering::Acquire) {
                workers.retain(|(_, task)| !task.is_finished());
                let Ok((mut stream, peer)) = socket.accept() else {
                    thread::park_timeout(Duration::from_millis(4));
                    continue;
                };
                if !peer.ip().is_loopback() {
                    continue;
                }
                if stream
                    .set_write_timeout(Some(Duration::from_secs(60)))
                    .is_err()
                {
                    continue;
                }
                if workers.len() >= 64 {
                    let _ = codec::failure(&mut stream, "connection limit reached", true);
                    continue;
                }
                let Ok(control) = stream.try_clone() else {
                    continue;
                };
                let engine = engine.clone();
                let done = closing.clone();
                count.fetch_add(1, Ordering::Relaxed);
                let slot = ClientSlot(count.clone());
                if let Ok(task) =
                    thread::Builder::new()
                        .name("pg-session".into())
                        .spawn(move || {
                            let _slot = slot;
                            let _ = connection(&stream, &engine, &done);
                            let _ = stream.shutdown(Shutdown::Both);
                        })
                {
                    workers.push((control, task));
                }
            }
            for (stream, _) in &workers {
                let _ = stream.shutdown(Shutdown::Both);
            }
            for (_, task) in workers {
                let _ = task.join();
            }
        })?;
    Ok(Server {
        port,
        active,
        stop,
        listener: Some(listener),
    })
}

fn startup(input: &mut impl Read, out: &mut impl Write) -> Result<(String, String)> {
    for _ in 0..3 {
        let buf = codec::read_frame(input, 10000)?;
        let mut msg = Payload(&buf);
        match msg.i32()? {
            80877103 | 80877104 => {
                msg.finish()?;
                out.write_all(b"N")?;
                out.flush()?;
                continue;
            }
            196608 => {}
            _ => bail!("expected PostgreSQL protocol version 3.0"),
        }
        let (mut user, mut db) = ("", "");
        loop {
            let key = msg.text()?;
            if key.is_empty() {
                break;
            }
            let value = msg.text()?;
            match key {
                "user" => user = value,
                "database" => db = value,
                "client_encoding" => ensure!(
                    matches!(
                        value.to_ascii_uppercase().as_str(),
                        "UTF8" | "UTF-8" | "UNICODE"
                    ),
                    "only UTF8 is supported"
                ),
                _ => {}
            }
        }
        msg.finish()?;
        ensure!(!user.is_empty(), "missing startup user");
        if db.is_empty() {
            db = user;
        }
        send(out, b'R', &[0; 4])?;
        for (key, value) in [
            ("server_version", "15.0 (FerroDB)"),
            ("server_encoding", "UTF8"),
            ("client_encoding", "UTF8"),
            ("DateStyle", "ISO, MDY"),
            ("integer_datetimes", "on"),
            ("TimeZone", "UTC"),
            ("standard_conforming_strings", "on"),
            ("session_authorization", user),
            ("is_superuser", "off"),
        ] {
            send(out, b'S', format!("{key}\0{value}\0").as_bytes())?;
        }
        let mut backend = [0; 8];
        getrandom::fill(&mut backend)
            .map_err(|_| anyhow::anyhow!("backend identifier unavailable"))?;
        backend[0] &= 0x7f;
        send(out, b'K', &backend)?;
        return Ok((user.to_owned(), db.to_owned()));
    }
    bail!("too many negotiation requests")
}

//A shutdown on a cloned socket may leave a blocking recv on Windows alive.
//Retry short timeouts inside Read, so even a partially received frame keeps
//its exact position across wakeups.
struct Input<'a> {
    socket: &'a TcpStream,
    stop: &'a AtomicBool,
    start: Option<Instant>,
}
impl Read for Input<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::ErrorKind;
        let mut socket = self.socket;
        while !self.stop.load(Ordering::Acquire) {
            if self
                .start
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(10))
            {
                return Err(ErrorKind::TimedOut.into());
            }
            match socket.read(buf) {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue
                }
                r => return r,
            }
        }
        Ok(0)
    }
}
fn connection(stream: &TcpStream, engine: &Engine, stop: &AtomicBool) -> Result<()> {
    //Windows accepts sockets in the listener's nonblocking mode.
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut input = BufReader::new(Input {
        socket: stream,
        stop,
        start: Some(Instant::now()),
    });
    let mut out = BufWriter::new(stream);
    let (user, database) = match startup(&mut input, &mut out) {
        Ok(start) => start,
        Err(e) => return codec::failure(&mut out, &e.to_string(), true),
    };
    input.get_mut().start = None;
    let mut client = query::Client::new(engine.session()?, user, database);
    client.ready(&mut out)?;
    let mut discard = false;
    loop {
        let mut kind = [0u8];
        input.read_exact(&mut kind)?;
        let data = match codec::read_frame(&mut input, codec::LIMIT) {
            Ok(b) => b,
            Err(e) => return codec::failure(&mut out, &e.to_string(), true),
        };
        let tag = kind[0];
        if tag == b'X' {
            return Ok(());
        }
        if discard && tag != b'S' {
            continue;
        }
        discard = false;
        if let Err(err) = client.message(tag, Payload(&data), &mut out) {
            client.abort();
            codec::failure(&mut out, &err.to_string(), false)?;
            discard = !matches!(tag, b'Q' | b'S');
        }
        if matches!(tag, b'Q' | b'S') {
            client.ready(&mut out)?
        } else {
            out.flush()?;
        }
    }
}
