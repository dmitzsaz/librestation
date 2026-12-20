//! ZiGate subset used by zigbee-herdsman. The B91 owns the network and keys.
//! Never forward a ZiGate command number directly: the namespaces overlap.
use crate::hci;
use std::io;

fn be(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn xor(data: &[u8]) -> u8 {
    data.iter().fold(0, |v, b| v ^ b)
}

// Incoming commands do not include LQI. Outgoing frames include it in
// both the length and checksum, even for local administrative responses.
fn frame(code: u16, data: &[u8], lqi: u8) -> Vec<u8> {
    let code = code.to_be_bytes();
    let len = (data.len() as u16 + 1).to_be_bytes();
    let checksum = xor(&code) ^ xor(&len) ^ xor(data) ^ lqi;
    let mut result = vec![1];
    for b in code
        .into_iter()
        .chain(len)
        .chain([checksum])
        .chain(data.iter().copied())
        .chain([lqi])
    {
        if b <= 0x10 {
            result.extend([2, b ^ 0x10]);
        } else {
            result.push(b);
        }
    }
    result.push(3);
    result
}

#[derive(Default)]
pub struct Session {
    body: Option<Vec<u8>>,
    escaped: bool,
    seq: u8,
}

impl Session {
    pub fn decode(&mut self, byte: u8) -> Option<(u16, Vec<u8>)> {
        match byte {
            1 => {
                self.body = Some(Vec::new());
                self.escaped = false;
            }
            2 if !self.escaped => self.escaped = true,
            3 => {
                let body = self.body.take()?;
                if !self.escaped
                    && body.len() >= 5
                    && usize::from(be(&body[2..])) == body.len() - 5
                    && xor(&body) == 0
                {
                    return Some((be(&body), body[5..].to_vec()));
                }
            }
            _ => {
                let body = self.body.as_mut()?;
                if body.len() >= 260 {
                    self.body = None;
                } else {
                    body.push(if self.escaped { byte ^ 0x10 } else { byte });
                }
                self.escaped = false;
            }
        }
        None
    }

    pub fn request(
        &mut self,
        radio: &hci::Gateway,
        cmd: u16,
        data: &[u8],
        mut exchange: impl FnMut(u16, &[u8], Option<u16>) -> io::Result<Option<Vec<u8>>>,
    ) -> io::Result<Vec<u8>> {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let [hi, lo] = cmd.to_be_bytes();
        let status = |rc| frame(0x8000, &[rc, seq, hi, lo], 0);
        let mut reply = status(0);
        match (cmd, data) {
            // ZiGate reset applies only to this virtual adapter.
            (0x11, []) => {
                self.seq = 0;
                return Ok(frame(0x8006, &[1], 0));
            }
            (0x10, []) => reply.extend(frame(0x8010, &radio.version, 0)),
            (0x09 | 0x24, []) => {
                let Some(net) = exchange(0x45, &[], Some(0x8045))?.filter(|n| hci::coordinator(n))
                else {
                    return Ok(status(1));
                };
                if cmd == 0x24 {
                    reply.extend(frame(0x8024, &[0, net[13], net[14]], 0));
                } else {
                    let Some(channel) = exchange(0x905, &[], Some(0x8905))? else {
                        return Ok(status(1));
                    };
                    if channel != [radio.channel] {
                        return Ok(status(1));
                    }
                    reply.extend(frame(
                        0x8009,
                        &[&net[13..23], &net[3..13], &channel].concat(),
                        0,
                    ));
                }
            }
            // Resume only. Herdsman sends these even for an existing network.
            // Never install its proposed key, change PAN or allow a channel move.
            (2, [1]) | (0x23, [0]) => {}
            (0x21, [a, b, c, d])
                if u32::from_be_bytes([*a, *b, *c, *d]) == 1u32 << radio.channel => {}
            (0x22, _) if data.len() == 17 => {}
            (0x20, _) if data.len() == 8 => {}
            (0x60, [2, 0, 0, 1, 1, 3, 0x85]) => {} // herdsman's local default bind group 901

            // The NCP cannot loop ZDO requests back to itself (NWK 0xc1).
            // Describe the bridge's HA endpoint 1 (Combined Interface).
            (0x45, [0, 0]) => reply.extend(zdo(0x8005, &[0, 0], &[seq, 0, 0, 0, 1, 1])),
            (0x43, [0, 0, 1]) => reply.extend(zdo(
                0x8004,
                &[0, 0],
                &[seq, 0, 0, 0, 8, 1, 4, 1, 7, 0, 0, 0, 0],
            )),
            (0x43, [0, 0, _]) => reply.extend(zdo(0x8004, &[0, 0], &[seq, 0x82, 0, 0, 0])),
            _ => {
                let Some((code, payload)) = native(cmd, data) else {
                    return Ok(status(2));
                };
                // APS requests have a separate accept/reject followed later
                // by a delivery confirmation. Other commands use the HCI ACK.
                let pending = (code == 0x0901).then_some(0x8901);
                let Some(response) = exchange(code, &payload, pending)? else {
                    return Ok(status(1));
                };
                if pending.is_some() && !matches!(&response[..], [0, _]) {
                    return Ok(status(1));
                }
            }
        }
        Ok(reply)
    }
}

/// All multibyte fields in ZiGate requests and Telink HCI are big endian.
fn native(cmd: u16, data: &[u8]) -> Option<(u16, Vec<u8>)> {
    let (code, payload) = match (cmd, data) {
        (0x40, _) if data.len() == 10 => (0x10, [&[0xff, 0xfd][..], data].concat()),
        (0x41, [_, _, _, _]) => (0x11, [&data[..2], data].concat()),
        (0x42, [_, _]) => (0x12, [data, data].concat()),
        (0x43, [_, _, _]) => (0x13, [&data[..2], data].concat()),
        (0x45, [_, _]) => (0x15, [data, data].concat()),
        (0x4e, [_, _, _]) => (0x30, data.to_vec()),
        (0x49, [_, _, 0..=254, 1]) => (0x34, data.to_vec()),
        (0x30 | 0x31, _) => {
            let len = match (data.len(), data.get(11)) {
                (15, Some(1)) => 14, // ZiGate appends a dummy group endpoint
                (21, Some(3)) => 21,
                _ => return None,
            };
            (cmd - 0x10, data[..len].to_vec())
        }
        // Raw APS: address, endpoints, cluster, profile, security, radius,
        // length, ZCL. Telink expects profile first and a 16-bit length.
        (0x530, [1 | 2, _, _, 1..=240, _, _, _, _, _, 2, _, len, zcl @ ..])
            if (3..=110).contains(len) && usize::from(*len) == zcl.len() && be(&data[7..]) != 0 =>
        {
            let mut payload = data[..5].to_vec();
            payload.extend(&data[7..9]);
            payload.extend(&data[5..7]);
            payload.extend([0, *len]);
            payload.extend(zcl);
            (0x901, payload)
        }
        _ => return None,
    };
    Some((code, payload))
}

fn zdo(cluster: u16, src: &[u8], payload: &[u8]) -> Vec<u8> {
    let [hi, lo] = cluster.to_be_bytes();
    let mut data = vec![0, 0, 0, hi, lo, 0, 0, 2, src[0], src[1], 2, 0, 0];
    data.extend(payload);
    frame(0x8002, &data, 0)
}

/// Telink swaps individual fields of ZDP responses to big endian. Restore
/// on-air little endian before encapsulating as ZiGate DataIndication.
fn zdo_response(cmd: u16, data: &[u8]) -> Option<Vec<u8>> {
    let cluster = match cmd {
        0x8010 => 0x8000,
        0x8011 => 0x8001,
        0x8012 => 0x8002,
        0x8013 => 0x8004,
        0x8015 => 0x8005,
        0x8020 => 0x8021,
        0x8021 => 0x8022,
        0x8030 => 0x8031,
        0x8034 => 0x8036,
        _ => return None,
    };
    let mut p = data.get(2..)?.to_vec(); // TSN, status, response body
    if *p.get(1)? == 0 {
        match cmd {
            0x8010 | 0x8011 => {
                p.get_mut(2..10)?.reverse();
                p.get_mut(10..12)?.reverse();
                if p.len() > 12 {
                    let entries = p.get_mut(14..)?;
                    if entries.len() % 2 != 0 {
                        return None;
                    }
                    for entry in entries.chunks_mut(2) {
                        entry.reverse()
                    }
                }
            }
            0x8012 => {
                if p.len() != 17 {
                    return None;
                }
                for i in [2, 7, 10, 12, 14] {
                    p[i..i + 2].reverse()
                }
            }
            0x8013 => {
                p.get_mut(2..4)?.reverse();
                if usize::from(*p.get(4)?) + 5 != p.len() {
                    return None;
                }
                p.get_mut(6..8)?.reverse();
                p.get_mut(8..10)?.reverse();
                let mut index = 11;
                for _ in 0..2 {
                    let count = usize::from(*p.get(index)?);
                    index += 1;
                    for _ in 0..count {
                        p.get_mut(index..index + 2)?.reverse();
                        index += 2;
                    }
                }
                if index != p.len() {
                    return None;
                }
            }
            0x8015 => {
                p.get_mut(2..4)?.reverse();
                if usize::from(*p.get(4)?) + 5 != p.len() {
                    return None;
                }
            }
            0x8030 => {
                if usize::from(*p.get(4)?) * 22 + 5 != p.len() {
                    return None;
                }
                for entry in p[5..].chunks_mut(22) {
                    entry[..8].reverse();
                    entry[8..16].reverse();
                    entry[16..18].reverse();
                }
            }
            _ => {}
        }
    }
    Some(zdo(cluster, &data[..2], &p))
}

pub fn indication(cmd: u16, data: &[u8]) -> Option<Vec<u8>> {
    match cmd {
        0x8043 if data.len() == 11 => Some(frame(0x004d, data, 0)),
        0x8202 if data.len() == 11 => Some(frame(0x8048, &data[2..], 0)),
        0x8200 if data.len() == 9 && data[0] == 2 => {
            let code = if data[7] == 0 { 0x8012 } else { 0x8702 };
            Some(frame(
                code,
                &[data[7], data[3], data[4], 2, data[1], data[2], data[8]],
                0,
            ))
        }
        0x8902 if data.len() >= 16 && data[0] == 2 && data[3] == 2 => {
            let n = usize::from(be(&data[12..]));
            if n + 16 != data.len() {
                return None;
            }
            let mut payload = vec![0];
            payload.extend(&data[8..12]);
            payload.extend(&data[6..8]);
            payload.extend(&data[..6]);
            payload.extend(&data[14..14 + n]);
            Some(frame(0x8002, &payload, data[14 + n]))
        }
        _ => zdo_response(cmd, data),
    }
}
