use crate::error::{Result, io_error, sdb_error};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::Instant;

pub(crate) const PROTOCOL_VERSION: u32 = 0x0100_0000;
pub(crate) const MAX_PAYLOAD: u32 = 256 * 1024;
pub(crate) const MAX_MESSAGE_PAYLOAD: u32 = 1024 * 1024;

pub(crate) const CMD_CNXN: u32 = pack_command(b"CNXN");
pub(crate) const CMD_OPEN: u32 = pack_command(b"OPEN");
pub(crate) const CMD_OKAY: u32 = pack_command(b"OKAY");
pub(crate) const CMD_WRTE: u32 = pack_command(b"WRTE");
pub(crate) const CMD_CLSE: u32 = pack_command(b"CLSE");

const fn pack_command(name: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*name)
}

pub(crate) fn command_name(command: u32) -> String {
    let bytes = command.to_le_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic()) { String::from_utf8_lossy(&bytes).into_owned() } else { format!("0x{command:08x}") }
}

pub(crate) fn checksum(payload: &[u8]) -> u32 {
    payload.iter().fold(0u32, |sum, &byte| sum.wrapping_add(u32::from(byte)))
}

pub(crate) struct Message {
    pub(crate) command: u32,
    pub(crate) arg0: u32,
    pub(crate) arg1: u32,
    pub(crate) payload: Vec<u8>,
}

impl Message {
    pub(crate) fn new(command: u32, arg0: u32, arg1: u32, payload: Vec<u8>) -> Message {
        Message { command, arg0, arg1, payload }
    }

    fn header(&self) -> [u8; 24] {
        let mut header = [0u8; 24];
        header[0..4].copy_from_slice(&self.command.to_le_bytes());
        header[4..8].copy_from_slice(&self.arg0.to_le_bytes());
        header[8..12].copy_from_slice(&self.arg1.to_le_bytes());
        header[12..16].copy_from_slice(&(self.payload.len() as u32).to_le_bytes());
        header[16..20].copy_from_slice(&checksum(&self.payload).to_le_bytes());
        header[20..24].copy_from_slice(&(self.command ^ 0xffff_ffff).to_le_bytes());
        header
    }
}

pub(crate) fn write_message(stream: &mut TcpStream, message: &Message) -> Result<()> {
    stream.write_all(&message.header())?;
    if !message.payload.is_empty() {
        stream.write_all(&message.payload)?;
    }
    Ok(())
}

pub(crate) fn read_message(stream: &mut TcpStream, deadline: Option<Instant>) -> Result<Message> {
    let mut header = [0u8; 24];
    read_exact(stream, &mut header, deadline)?;
    let command = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let arg0 = u32::from_le_bytes(header[4..8].try_into().unwrap());
    let arg1 = u32::from_le_bytes(header[8..12].try_into().unwrap());
    let length = u32::from_le_bytes(header[12..16].try_into().unwrap());
    let sum = u32::from_le_bytes(header[16..20].try_into().unwrap());
    let magic = u32::from_le_bytes(header[20..24].try_into().unwrap());
    if magic != command ^ 0xffff_ffff {
        return Err(sdb_error(format!("sdb: bad magic for {}", command_name(command))));
    }
    if length > MAX_MESSAGE_PAYLOAD {
        return Err(sdb_error(format!("sdb: payload length {length} over the limit")));
    }
    let mut payload = vec![0u8; length as usize];
    read_exact(stream, &mut payload, deadline)?;
    if checksum(&payload) != sum {
        return Err(sdb_error("sdb: payload checksum mismatch"));
    }
    Ok(Message { command, arg0, arg1, payload })
}

fn read_exact(stream: &mut TcpStream, buffer: &mut [u8], deadline: Option<Instant>) -> Result<()> {
    let mut filled = 0;
    while filled < buffer.len() {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(sdb_error("sdb: timed out"));
        }
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => return Err(io_error(std::io::Error::new(ErrorKind::UnexpectedEof, "sdb: connection closed early"))),
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Err(sdb_error("sdb: timed out"));
                }
                if deadline.is_none() {
                    return Err(io_error(e));
                }
            }
            Err(e) => return Err(io_error(e)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_packs_little_endian() {
        assert_eq!(CMD_CNXN, u32::from_le_bytes(*b"CNXN"));
        assert_eq!(command_name(CMD_WRTE), "WRTE");
    }

    #[test]
    fn a_header_round_trips() {
        let message = Message::new(CMD_WRTE, 1, 7, b"hello".to_vec());
        let header = message.header();
        let command = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let arg0 = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let arg1 = u32::from_le_bytes(header[8..12].try_into().unwrap());
        let length = u32::from_le_bytes(header[12..16].try_into().unwrap());
        let sum = u32::from_le_bytes(header[16..20].try_into().unwrap());
        let magic = u32::from_le_bytes(header[20..24].try_into().unwrap());
        assert_eq!(command, CMD_WRTE);
        assert_eq!(arg0, 1);
        assert_eq!(arg1, 7);
        assert_eq!(length, 5);
        assert_eq!(sum, checksum(b"hello"));
        assert_eq!(magic, CMD_WRTE ^ 0xffff_ffff);
    }

    #[test]
    fn a_checksum_sums_the_bytes() {
        assert_eq!(checksum(b""), 0);
        assert_eq!(checksum(&[1, 2, 3]), 6);
        assert_eq!(checksum(&[0xff, 0xff]), 0x1fe);
    }
}
