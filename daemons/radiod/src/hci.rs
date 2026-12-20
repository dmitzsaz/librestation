//! Telink gateway HCI. Never expose this command set directly to a TCP client.
use std::io::{self, ErrorKind, Read, Write};

pub const ACK: u16 = 0x8000;
pub const RCP: u16 = 0x9000;
pub const CHUNK: usize = 64;

fn invalid(reason: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0, |sum, b| sum ^ b)
}

pub fn send(port: &mut impl Write, cmd: u16, data: &[u8]) -> io::Result<()> {
    let mut frame = [0; 128];
    if data.len() > 121 {
        return Err(invalid("HCI payload too long"));
    }
    let n = data.len();
    frame[0] = 0x55;
    frame[1..3].copy_from_slice(&cmd.to_be_bytes());
    frame[3..5].copy_from_slice(&(n as u16).to_be_bytes());
    frame[5] = checksum(&frame[1..5]) ^ checksum(data);
    frame[6..6 + n].copy_from_slice(data);
    frame[6 + n] = 0xaa;
    port.write_all(&frame[..7 + n])
}

pub fn receive(port: &mut impl Read) -> io::Result<(u16, Vec<u8>)> {
    let mut hdr = [0; 6];
    port.read_exact(&mut hdr)?;
    let size = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
    if hdr[0] != 0x55 || size > 255 {
        return Err(invalid("invalid Telink HCI header"));
    }
    let mut payload = vec![0; size + 1];
    port.read_exact(&mut payload)?;
    if payload.pop() != Some(0xaa) || checksum(&hdr[1..]) != checksum(&payload) {
        return Err(invalid("corrupt Telink HCI frame"));
    }
    Ok((u16::from_be_bytes([hdr[1], hdr[2]]), payload))
}

/// Issue exactly one command at a time. Dispatch unrelated notifications even
/// while waiting for the ACK. A negative ACK is an application error, not a
/// broken UART. A timeout loses framing, so close the port and let init retry.
pub fn exchange(
    port: &mut (impl Read + Write),
    cmd: u16,
    payload: &[u8],
    response: Option<u16>,
    mut notify: impl FnMut(u16, &[u8]),
) -> io::Result<Option<Vec<u8>>> {
    send(port, cmd, payload)?;
    let mut ack = false;
    let mut result = response.is_none().then(Vec::new);
    let start = std::time::Instant::now();
    while start.elapsed().as_secs() < 2 {
        let (code, data) = receive(port)?;
        if code == ACK {
            if data.len() != 4 || data[..2] != cmd.to_be_bytes() {
                return Err(invalid("unexpected HCI ACK"));
            }
            if data[2] != 0 {
                return Ok(None);
            }
            ack = true;
        } else if Some(code) == response {
            result = Some(data);
        } else {
            notify(code, &data);
        }
        if ack && result.is_some() {
            return Ok(result);
        }
    }
    Err(io::Error::new(ErrorKind::TimedOut, "missing HCI reply"))
}

pub struct Gateway {
    pub version: [u8; 4],
    pub channel: u8,
    pub formed: bool,
}

impl Gateway {
    pub fn identify(port: &mut (impl Read + Write)) -> io::Result<Self> {
        let mut query = |cmd| {
            exchange(port, cmd, &[], Some(cmd | 0x8000), |_, _| {})?
                .ok_or_else(|| invalid("Telink query failed"))
        };
        let info = query(0x0900)?;
        if info.len() != 12 || info[4..8] != [0x14, 0x0a, 0x05, 0x80] {
            return Err(invalid("expected Orion B91 gateway (140a:0580)"));
        }
        let network = query(0x0045)?;
        if network.len() != 23 {
            return Err(invalid("invalid Zigbee network status"));
        }
        let channel = query(0x0905)?;
        let [channel] = channel[..] else {
            return Err(invalid("invalid Zigbee channel"));
        };
        let version = info[..4].try_into().unwrap();
        eprintln!("Telink B91, firmware {version:02x?}");
        Ok(Self {
            version,
            channel,
            formed: coordinator(&network) && (11..=26).contains(&channel),
        })
    }
}

/// ZigbeeGetLocalNwkInfo: type, capabilities, formed, PAN ID, extended
/// PAN ID, short address, IEEE. Never resume a router or an unformed network.
pub fn coordinator(network: &[u8]) -> bool {
    network.len() == 23
        && network[0] == 0
        && network[2] == 1
        && network[3..5] != [0xff; 2]
        && network[13..15] == [0; 2]
        && network[15..] != [0; 8]
        && network[15..] != [0xff; 8]
}
