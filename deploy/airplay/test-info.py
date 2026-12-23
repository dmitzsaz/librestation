"""Check both AirPlay 2 /info responses on an idle Orion without starting playback."""

import argparse
import base64
import http.client
import plistlib
import socket


def get_info(host, body):
    headers = ["GET /info RTSP/1.0", "CSeq: 1", f"Content-Length: {len(body)}"]
    if body:
        headers.append("Content-Type: application/x-apple-binary-plist")
    with socket.create_connection((host, 7000), timeout=5) as conn, conn.makefile("rb") as reply:
        conn.sendall(("\r\n".join(headers) + "\r\n\r\n").encode() + body)
        status = reply.readline().strip()
        assert status == b"RTSP/1.0 200 OK", status
        size = int(http.client.parse_headers(reply)["Content-Length"])
        assert 0 < size <= 65536, size
        return plistlib.loads(reply.read(size))


def check_info(info, buffered):
    features = info["features"]
    assert bool(features & (1 << 40)) == buffered, hex(features)
    for bit in (41, 46, 47, 48, 50):  # PTP, pairing and Now Playing metadata
        assert features & (1 << bit), (bit, hex(features))
    assert info["model"] == "AudioAccessory6,1"
    assert info["volumeControlType"] == 3

    # TXT strings have a one-byte length prefix. The feature words are low first.
    txt = {}
    data = info["txtAirPlay"]
    while data:
        size = data[0]
        key, _, value = data[1 : 1 + size].decode().partition("=")
        txt[key] = value
        data = data[1 + size :]
    low, high = (int(word, 16) for word in txt["features"].split(","))
    assert features == (high << 32) | low
    encoded = base64.b64encode(features.to_bytes(8, "little")).decode().rstrip("=")
    assert txt["fex"] == info["featuresEx"] == encoded

    formats = info["supportedFormats"]
    assert formats["audioStream"] == 0x40000, formats
    if buffered:
        assert formats["bufferStream"] & 0xE40000 == 0xE40000, formats
    else:
        assert "bufferStream" not in formats, formats
    print(info["name"], hex(features), encoded, formats)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host")
    parser.add_argument("mode", choices=["mixed", "realtime"])
    args = parser.parse_args()
    qualifier = plistlib.dumps({"qualifier": ["txtAirPlay"]}, fmt=plistlib.FMT_BINARY)
    for body in (qualifier, b""):
        check_info(get_info(args.host, body), args.mode == "mixed")
