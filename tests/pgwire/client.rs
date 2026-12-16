//! Minimal independent v3 client. No server codec is used here.
use anyhow::{ensure, Result};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, TcpStream},
    time::Duration,
};

#[derive(Debug)]
pub struct Response(Vec<(u8, Vec<u8>)>);

impl Response {
    pub fn tags(&self) -> String {
        self.0.iter().map(|(tag, _)| char::from(*tag)).collect()
    }

    pub fn bodies(&self, kind: u8) -> impl Iterator<Item = &[u8]> {
        self.0
            .iter()
            .filter(move |(tag, _)| *tag == kind)
            .map(|(_, data)| data.as_slice())
    }

    pub fn first(&self, kind: u8) -> &[u8] {
        self.bodies(kind)
            .next()
            .unwrap_or_else(|| panic!("missing {} in {self:?}", char::from(kind)))
    }

    pub fn sqlstate(&self) -> &str {
        let data = self.first(b'E');
        assert_eq!(data.last(), Some(&0));
        let fields = || data.split(|b| *b == 0);
        for id in b"SMC" {
            assert!(fields().any(|f| f.first() == Some(id) && f.len() > 1));
        }
        let code = fields().find_map(|f| f.strip_prefix(b"C")).unwrap();
        assert_eq!(code.len(), 5);
        std::str::from_utf8(code).unwrap()
    }

    pub fn rows(&self) -> Vec<Vec<Option<&str>>> {
        self.bodies(b'D')
            .map(|mut bytes| {
                let mut n = [0; 2];
                bytes.read_exact(&mut n).unwrap();
                let row = (0..u16::from_be_bytes(n))
                    .map(|_| {
                        let mut length = [0; 4];
                        bytes.read_exact(&mut length).unwrap();
                        let len = i32::from_be_bytes(length);
                        if len == -1 {
                            return None;
                        }
                        let (cell, rest) = bytes.split_at(usize::try_from(len).unwrap());
                        bytes = rest;
                        Some(std::str::from_utf8(cell).unwrap())
                    })
                    .collect();
                assert!(bytes.is_empty());
                row
            })
            .collect()
    }

    pub fn columns(&self) -> Vec<(&str, u32, u16)> {
        let mut data = self.first(b'T');
        let n = u16::from_be_bytes(data[..2].try_into().unwrap());
        data = &data[2..];
        let columns = (0..n)
            .map(|_| {
                let end = data.iter().position(|b| *b == 0).unwrap();
                let name = std::str::from_utf8(&data[..end]).unwrap();
                let fields = &data[end + 1..];
                let oid = u32::from_be_bytes(fields[6..10].try_into().unwrap());
                let fmt = u16::from_be_bytes(fields[16..18].try_into().unwrap());
                data = &fields[18..];
                (name, oid, fmt)
            })
            .collect();
        assert!(data.is_empty());
        columns
    }
}

pub struct Client(pub TcpStream);

impl Client {
    pub fn connect(port: u16) -> Result<Self> {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        stream.set_nodelay(true)?;
        Ok(Self(stream))
    }

    pub fn startup(&mut self) -> Result<Response> {
        let body = b"\0\x03\0\0user\0analyst\0database\0warehouse\0client_encoding\0UTF8\0\0";
        self.0.write_all(&(4 + body.len() as u32).to_be_bytes())?;
        for part in body.chunks(7) {
            self.0.write_all(part)?;
        }
        let startup = self.ready(b'I')?;
        assert_eq!(startup.first(b'R'), [0; 4]);
        assert_eq!(startup.first(b'K').len(), 8);
        assert!(startup
            .bodies(b'S')
            .any(|p| p == b"client_encoding\0UTF8\0"));
        Ok(startup)
    }

    pub fn open(port: u16) -> Result<Self> {
        let mut s = Self::connect(port)?;
        s.startup()?;
        Ok(s)
    }

    pub fn frame(&mut self, kind: u8, payload: &[u8]) -> Result<()> {
        let mut bytes = vec![kind];
        bytes.extend((4 + payload.len() as u32).to_be_bytes());
        bytes.extend(payload);
        self.0.write_all(&bytes)?;
        Ok(())
    }

    pub fn receive(&mut self) -> Result<(u8, Vec<u8>)> {
        let mut header = [0; 5];
        self.0.read_exact(&mut header)?;
        let length = u32::from_be_bytes(header[1..].try_into()?) as usize;
        ensure!(
            (4..=1 << 20).contains(&length),
            "unexpected response length {length}"
        );
        let mut data = vec![0; length - 4];
        self.0.read_exact(&mut data)?;
        Ok((header[0], data))
    }

    pub fn ready(&mut self, state: u8) -> Result<Response> {
        let mut response = Response(Vec::new());
        loop {
            let frame = self.receive()?;
            let done = frame.0 == b'Z';
            response.0.push(frame);
            if done {
                assert_eq!(response.first(b'Z'), [state], "{response:?}");
                return Ok(response);
            }
        }
    }

    pub fn query(&mut self, sql: &str, state: u8) -> Result<Response> {
        self.frame(b'Q', format!("{sql}\0").as_bytes())?;
        self.ready(state)
    }

    pub fn ok(&mut self, sql: &str, state: u8) -> Result<Response> {
        let r = self.query(sql, state)?;
        ensure!(!r.tags().contains('E'), "{sql}: {r:?}");
        Ok(r)
    }

    pub fn parse(&mut self, name: &str, sql: &str, oids: &[u32]) -> Result<()> {
        let mut data = format!("{name}\0{sql}\0").into_bytes();
        data.extend((oids.len() as u16).to_be_bytes());
        for oid in oids {
            data.extend(oid.to_be_bytes());
        }
        self.frame(b'P', &data)
    }

    pub fn bind(
        &mut self,
        portal: &str,
        name: &str,
        params: &[Option<&[u8]>],
        binary_in: bool,
        binary_out: bool,
    ) -> Result<()> {
        let mut data = format!("{portal}\0{name}\0").into_bytes();
        data.extend([0, 1, 0, u8::from(binary_in)]);
        data.extend((params.len() as u16).to_be_bytes());
        for param in params {
            match param {
                None => data.extend((-1i32).to_be_bytes()),
                Some(bytes) => {
                    data.extend((bytes.len() as u32).to_be_bytes());
                    data.extend(*bytes);
                }
            }
        }
        data.extend([0, 1, 0, u8::from(binary_out)]);
        self.frame(b'B', &data)
    }

    pub fn execute(&mut self, portal: &str, count: u32) -> Result<()> {
        let mut data = format!("{portal}\0").into_bytes();
        data.extend(count.to_be_bytes());
        self.frame(b'E', &data)
    }

    pub fn sync(&mut self, state: u8) -> Result<Response> {
        self.frame(b'S', &[])?;
        self.ready(state)
    }
}
