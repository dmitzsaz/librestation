use super::*;
use std::os::unix::net::UnixStream;
use std::thread;

const RADIO: hci::Gateway = hci::Gateway {
    version: [0x15, 0x1a, 0x30, 1],
    channel: 11,
    formed: true,
};
const NETWORK: [u8; 23] = [
    0, 0x8f, 1, 0x12, 0x34, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 8, 7, 6, 5, 4, 3, 2, 1,
];
const RESET: [u8; 10] = [1, 2, 0x10, 0x11, 2, 0x10, 2, 0x10, 0x11, 3];

fn decode(bytes: &[u8]) -> Vec<(u16, Vec<u8>)> {
    let mut session = zigate::Session::default();
    bytes.iter().filter_map(|b| session.decode(*b)).collect()
}

#[test]
fn private_access_is_explicit() {
    for (bind, allow) in [
        ("0.0.0.0", "10.0.0.1"),
        ("10.0.0.3", "0.0.0.0/0"),
        ("10.0.0.3", "10.1.1.2/24"),
        ("10.0.0.3", "127.0.0.1"),
        ("172.17.1.1", "172.16.0.0/11"),
        ("192.168.1.1", "192.168.0.0/15"),
        ("10.0.0.3", "10.0.0.1/33"),
        ("127.0.0.1", "10.0.0.1"),
    ] {
        assert!(Access::parse(bind, allow).is_none())
    }
    let access = Access::parse("10.2.0.9", "10.2.0.0/24").unwrap();
    assert!(access.accepts(Ipv4Addr::new(10, 2, 0, 55)));
    assert!(!access.accepts(Ipv4Addr::new(10, 2, 1, 55)));
    let ip = Access::parse("10.2.0.9", "10.2.0.1").unwrap();
    assert!(!ip.accepts(Ipv4Addr::new(10, 2, 0, 2)));
}

#[test]
fn zoh_and_thread_never_share_one_spinel_instance() {
    for (mode, zigbee, rcp) in [
        ("dual", true, Some(6639)),
        ("zigbee", true, None),
        ("thread", false, Some(6639)),
        ("zoh", false, Some(6638)),
    ] {
        let c = Config::parse(&[mode.into(), "127.0.0.1".into(), "127.0.0.1".into()]).unwrap();
        assert_eq!((c.zigbee, c.rcp_port), (zigbee, rcp));
    }
}

#[test]
fn hci_checks_boundaries_and_accepts_response_before_ack() {
    let (mut host, mut device) = UnixStream::pair().unwrap();
    let info = [0x15, 0x1a, 0x30, 1, 0x14, 0x0a, 5, 0x80, 0, 3, 0x52, 0x58];
    for (cmd, body) in [
        (0x900u16, &info[..]),
        (0x45, &NETWORK[..]),
        (0x905, &[11][..]),
    ] {
        let [a, b] = cmd.to_be_bytes();
        hci::send(&mut device, cmd | 0x8000, body).unwrap();
        hci::send(&mut device, hci::ACK, &[a, b, 0, 0]).unwrap();
    }
    let radio = hci::Gateway::identify(&mut host).unwrap();
    assert!(radio.formed);
    assert_eq!(radio.channel, 11);
    for cmd in [0x900, 0x45, 0x905] {
        assert_eq!(hci::receive(&mut device).unwrap(), (cmd, vec![]));
    }
    let mut frame = vec![];
    hci::send(&mut frame, 0x9001, &[0x7e]).unwrap();
    assert_eq!(frame, [0x55, 0x90, 1, 0, 1, 0xee, 0x7e, 0xaa]);
    for i in [0, 3, 5, 7] {
        let mut bad = frame.clone();
        bad[i] ^= 1;
        assert!(hci::receive(&mut bad.as_slice()).is_err());
    }
    assert!(hci::send(&mut frame, 0x901, &[0; 122]).is_err());
    assert!(!hci::coordinator(&[0; 23]));
    hci::send(&mut device, hci::ACK, &[9, 0, 0, 0]).unwrap();
    hci::send(&mut device, 0x8900, &[0; 12]).unwrap();
    assert!(hci::Gateway::identify(&mut host).is_err());
}

#[test]
fn invalid_zigate_frames_resynchronize() {
    let mut bytes = vec![1, 0x7f, 3, 1];
    bytes.extend([0x41; 1000]);
    let mut corrupt = RESET;
    corrupt[8] ^= 0x40;
    bytes.extend(corrupt);
    bytes.extend(RESET);
    assert_eq!(decode(&bytes), [(0x11, vec![])]);
}

#[test]
fn resume_cannot_overwrite_the_network() {
    let mut client = zigate::Session::default();
    for (cmd, payload, success) in [
        (0x11, &[][..], true),
        (0x12, &[], false),
        (0x20, &[0; 8], true),
        (0x21, &[0, 0, 8, 0], true),
        (0x21, &[0, 0, 16, 0], false),
        (0x22, &[0x55; 17], true),
        (0x4a, &[0; 12], false),
        (0x49, &[0xff, 0xfc, 255, 1], false),
        (0x9001, &[0], false),
        (
            0x530,
            &[2, 0, 0, 1, 1, 0, 6, 0, 0, 2, 30, 3, 1, 2, 3],
            false,
        ),
    ] {
        let reply = client
            .request(&RADIO, cmd, payload, |_, _, _| {
                panic!("unexpected UART write")
            })
            .unwrap();
        let packet = &decode(&reply)[0];
        if cmd == 0x11 {
            assert_eq!(packet.0, 0x8006);
        } else {
            assert_eq!(packet.1[0] == 0, success)
        }
    }
}

#[test]
fn native_requests_and_zcl_delivery() {
    let mut session = zigate::Session::default();
    for (cmd, data, expected, body) in [
        (
            0x49,
            &[0xff, 0xfc, 60, 1][..],
            0x34,
            &[0xff, 0xfc, 60, 1][..],
        ),
        (0x43, &[0xab, 0xcd, 1], 0x13, &[0xab, 0xcd, 0xab, 0xcd, 1]),
        (
            0x530,
            &[2, 0xab, 0xcd, 1, 2, 0, 6, 1, 4, 2, 30, 3, 1, 7, 2],
            0x901,
            &[2, 0xab, 0xcd, 1, 2, 1, 4, 0, 6, 0, 3, 1, 7, 2],
        ),
    ] {
        let mut sent = false;
        let reply = session
            .request(&RADIO, cmd, data, |code, payload, resp| {
                sent = true;
                assert_eq!(code, expected);
                assert_eq!(payload, body);
                Ok(Some(if resp == Some(0x8901) {
                    vec![0, 15]
                } else {
                    vec![]
                }))
            })
            .unwrap();
        assert!(sent);
        assert_eq!(decode(&reply)[0].1[0], 0);
    }
    let rx = [
        2, 0xab, 0xcd, 2, 0, 0, 2, 1, 1, 4, 0, 6, 0, 3, 0x18, 7, 1, 108, 0xf0,
    ];
    let frame = zigate::indication(0x8902, &rx).unwrap();
    assert_eq!(
        decode(&frame),
        [(
            0x8002,
            vec![0, 1, 4, 0, 6, 2, 1, 2, 0xab, 0xcd, 2, 0, 0, 0x18, 7, 1, 108]
        )]
    );
    assert!(zigate::indication(0x8902, &rx[..18]).is_none());
}

#[test]
fn zdo_on_air_endianness_and_truncation() {
    let descriptor = [
        0x12, 0x34, 9, 0, 0x12, 0x34, 12, 1, 1, 4, 0, 7, 0, 1, 0, 6, 1, 0x12, 0x34,
    ];
    let frame = zigate::indication(0x8013, &descriptor).unwrap();
    let data = &decode(&frame)[0].1;
    assert_eq!(data[3..5], [0x80, 4]);
    assert_eq!(
        data[13..],
        [9, 0, 0x34, 0x12, 12, 1, 4, 1, 7, 0, 0, 1, 6, 0, 1, 0x34, 0x12, 0]
    );
    for n in 0..descriptor.len() {
        assert!(zigate::indication(0x8013, &descriptor[..n]).is_none());
    }
    let mut invalid = descriptor;
    invalid[13] = 255;
    assert!(zigate::indication(0x8013, &invalid).is_none());
    assert!(zigate::indication(0x8030, &[0, 1, 2, 0, 1, 0, 1]).is_none());
}

fn connect(endpoint: &Endpoint) -> TcpStream {
    let addr = endpoint.listener.as_ref().unwrap().local_addr().unwrap();
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
}

fn read_frame(stream: &mut TcpStream) -> (u16, Vec<u8>) {
    let mut decoder = zigate::Session::default();
    loop {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        if let Some(frame) = decoder.decode(byte[0]) {
            return frame;
        }
    }
}

#[test]
fn both_ports_share_uart_without_sharing_clients_or_acknowledgements() {
    let access = Access::parse("127.0.0.1", "127.0.0.1").unwrap();
    let mut bridge = Bridge {
        zigbee: Endpoint::bind(access.bind, Some(0)).unwrap(),
        rcp: Endpoint::bind(access.bind, Some(0)).unwrap(),
    };
    let mut z = connect(&bridge.zigbee);
    let mut r = connect(&bridge.rcp);
    let zig_addr = z.peer_addr().unwrap();
    let (mut host, mut chip) = UnixStream::pair().unwrap();
    chip.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let worker = thread::spawn(move || bridge.run(&mut host, access, &RADIO));
    z.write_all(&RESET).unwrap();
    assert_eq!(read_frame(&mut z).0, 0x8006);
    let mut extra = TcpStream::connect(zig_addr).unwrap();
    extra
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    assert_eq!(extra.read(&mut [0]).unwrap(), 0);
    r.write_all(&[0x55; 70]).unwrap();
    let mut total = 0;
    while total < 70 {
        let (cmd, data) = hci::receive(&mut chip).unwrap();
        assert!((1..=64).contains(&data.len()));
        assert_eq!(cmd, 0x9000 | data.len() as u16);
        assert!(data.iter().all(|b| *b == 0x55));
        if total == 0 {
            hci::send(&mut chip, 0x8043, &[1; 11]).unwrap();
            hci::send(&mut chip, 0x9003, &[0x7e, 0xaa, 0x55]).unwrap();
        }
        hci::send(&mut chip, hci::ACK, &[0x90, data.len() as u8, 0, 0]).unwrap();
        total += data.len();
    }
    assert_eq!(read_frame(&mut z), (0x4d, [&[1; 11][..], &[0]].concat()));
    let mut out = [0; 3];
    r.read_exact(&mut out).unwrap();
    assert_eq!(out, [0x7e, 0xaa, 0x55]);
    drop(z);
    r.write_all(&[0x7e]).unwrap();
    assert_eq!(hci::receive(&mut chip).unwrap().0, 0x9001);
    hci::send(&mut chip, hci::ACK, &[0x90, 1, 1, 0]).unwrap();
    assert_eq!(r.read(&mut out).unwrap(), 0);
    let mut z = TcpStream::connect(zig_addr).unwrap();
    z.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    z.write_all(&RESET).unwrap();
    assert_eq!(read_frame(&mut z).0, 0x8006);
    drop(chip);
    assert!(worker.join().unwrap().is_err());
}

/// Optional protocol test. No physical UART, network joining or RF traffic.
/// The only peer is a Node process connected to an ephemeral loopback port.
#[test]
#[ignore = "requires NODE_PATH containing zigbee-herdsman 11.3.0"]
fn herdsman_virtual_device() {
    let access = Access::parse("127.0.0.1", "127.0.0.1").unwrap();
    let mut bridge = Bridge {
        zigbee: Endpoint::bind(access.bind, Some(0)).unwrap(),
        rcp: Endpoint::default(),
    };
    let addr = bridge
        .zigbee
        .listener
        .as_ref()
        .unwrap()
        .local_addr()
        .unwrap();
    let (mut host, mut chip) = UnixStream::pair().unwrap();
    chip.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
    let worker = thread::spawn(move || bridge.run(&mut host, access, &RADIO));
    let mut node = std::process::Command::new("node")
        .args(["tests/virtual-device.cjs", &addr.port().to_string()])
        .spawn()
        .unwrap();
    let mut joining = false;
    loop {
        let (cmd, p) = hci::receive(&mut chip).unwrap();
        let [a, b] = cmd.to_be_bytes();
        hci::send(&mut chip, hci::ACK, &[a, b, 0, 0]).unwrap();
        let response: &[u8] = match cmd {
            0x45 if !joining => &NETWORK,
            0x905 => &[11],
            0x34 => {
                assert_eq!(p, [0xff, 0xfc, 30, 1]);
                joining = true;
                continue;
            }
            0x45 => {
                // The client has finished enabling joins and is reading network state.
                joining = false;
                hci::send(
                    &mut chip,
                    0x8043,
                    &[0x12, 0x34, 1, 2, 3, 4, 5, 6, 7, 8, 0x8e],
                )
                .unwrap();
                &NETWORK
            }
            0x15 => {
                assert_eq!(p, [0x12, 0x34, 0x12, 0x34]);
                &[0x12, 0x34, 8, 0, 0x12, 0x34, 1, 1]
            }
            0x13 => {
                assert_eq!(p, [0x12, 0x34, 0x12, 0x34, 1]);
                &[
                    0x12, 0x34, 9, 0, 0x12, 0x34, 10, 1, 1, 4, 0, 0, 0, 1, 0, 6, 0,
                ]
            }
            0x20 => {
                assert_eq!(&p[..12], &[1, 2, 3, 4, 5, 6, 7, 8, 1, 0, 6, 3]);
                &[0x12, 0x34, 10, 0]
            }
            0x901 => {
                assert_eq!(
                    p,
                    [2, 0x12, 0x34, 1, 1, 1, 4, 0, 6, 0, 5, 0x10, 0x23, 0, 0, 0]
                );
                hci::send(&mut chip, 0x8901, &[0, 9]).unwrap();
                hci::send(
                    &mut chip,
                    0x8902,
                    &[
                        2, 0x12, 0x34, 2, 0, 0, 1, 1, 1, 4, 0, 6, 0, 8, 0x18, 0x23, 1, 0, 0, 0,
                        0x10, 1, 174, 0xf0,
                    ],
                )
                .unwrap();
                break;
            }
            _ => panic!("unexpected command {cmd:04x}"),
        };
        hci::send(&mut chip, cmd | 0x8000, response).unwrap();
    }
    assert!(node.wait().unwrap().success());
    drop(chip);
    assert!(worker.join().unwrap().is_err());
}
