//! 极简 RFC 5389 STUN 客户端：在同一 UDP 套接字上探测 NAT 映射后的公网地址与端口。
//!
//! 仅用于 NAT 候选地址发现，不承担设备身份认证（认证完全由后续 TLS 1.3 公钥指纹固定保证）。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use crate::verify::provider;

const MAGIC_COOKIE: u32 = 0x2112_A442;
const MAGIC_BYTES: [u8; 4] = MAGIC_COOKIE.to_be_bytes();
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_RESPONSE: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// 默认公共 STUN 服务器列表（兼顾国内与全球网络，仅用于反射外网映射端口）。
pub const DEFAULT_STUN_SERVERS: &[&str] = &[
    "stun.miwifi.com:3478",
    "stun.qq.com:3478",
    "stun.cloudflare.com:3478",
    "stun.l.google.com:19302",
];

/// 构造 20 字节 RFC 5389 STUN Binding Request。
pub fn encode_binding_request(txid: [u8; 12]) -> [u8; 20] {
    let mut pkt = [0u8; 20];
    pkt[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_BYTES);
    pkt[8..20].copy_from_slice(&txid);
    pkt
}

/// 解析 RFC 5389 STUN Binding Response，提取反射地址（优先 `XOR-MAPPED-ADDRESS`）。
pub fn parse_binding_response(buf: &[u8], expected_txid: [u8; 12]) -> Option<SocketAddr> {
    if buf.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    let msg_len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
    if msg_type != BINDING_RESPONSE
        || buf[4..8] != MAGIC_BYTES
        || buf[8..20] != expected_txid
        || buf.len() < 20 + msg_len
    {
        return None;
    }
    let attrs = &buf[20..20 + msg_len];
    let mut offset = 0;
    let mut fallback = None;
    while offset + 4 <= attrs.len() {
        let attr_type = u16::from_be_bytes([attrs[offset], attrs[offset + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([attrs[offset + 2], attrs[offset + 3]]));
        offset += 4;
        if offset + attr_len > attrs.len() {
            break;
        }
        let val = &attrs[offset..offset + attr_len];
        match attr_type {
            ATTR_XOR_MAPPED_ADDRESS => {
                if let Some(addr) = decode_addr(val, true, expected_txid) {
                    return Some(addr);
                }
            }
            ATTR_MAPPED_ADDRESS if fallback.is_none() => {
                fallback = decode_addr(val, false, expected_txid);
            }
            _ => {}
        }
        offset += (attr_len + 3) & !3;
    }
    fallback
}

fn decode_addr(val: &[u8], xor: bool, txid: [u8; 12]) -> Option<SocketAddr> {
    if val.len() < 8 {
        return None;
    }
    let family = val[1];
    let mut port = u16::from_be_bytes([val[2], val[3]]);
    if xor {
        port ^= (MAGIC_COOKIE >> 16) as u16;
    }
    if port == 0 {
        return None;
    }
    match family {
        0x01 if val.len() >= 8 => {
            let mut ip = [val[4], val[5], val[6], val[7]];
            if xor {
                for i in 0..4 {
                    ip[i] ^= MAGIC_BYTES[i];
                }
            }
            let addr = Ipv4Addr::from(ip);
            (!addr.is_unspecified()).then_some(SocketAddr::new(IpAddr::V4(addr), port))
        }
        0x02 if val.len() >= 20 => {
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&val[4..20]);
            if xor {
                for i in 0..4 {
                    ip[i] ^= MAGIC_BYTES[i];
                }
                for i in 0..12 {
                    ip[4 + i] ^= txid[i];
                }
            }
            let addr = Ipv6Addr::from(ip);
            (!addr.is_unspecified()).then_some(SocketAddr::new(IpAddr::V6(addr), port))
        }
        _ => None,
    }
}

/// 在给定 `UdpSocket` 上向默认 STUN 服务器探测反射地址（必须在即将打洞的同一套接字上调用）。
pub fn discover_reflexive(socket: &UdpSocket, timeout: Duration) -> Option<SocketAddr> {
    discover_reflexive_with_servers(socket, DEFAULT_STUN_SERVERS, timeout)
}

/// 在给定 `UdpSocket` 上向指定 STUN 服务器列表探测反射地址。
pub fn discover_reflexive_with_servers(
    socket: &UdpSocket,
    servers: &[&str],
    timeout: Duration,
) -> Option<SocketAddr> {
    let want_v6 = socket.local_addr().ok().is_some_and(|a| a.is_ipv6());
    let mut txid = [0u8; 12];
    if provider().secure_random.fill(&mut txid).is_err() {
        return None;
    }
    let req = encode_binding_request(txid);
    let mut sent = 0usize;
    for srv in servers {
        let Ok(addrs) = srv.to_socket_addrs() else {
            continue;
        };
        if let Some(target) = addrs.into_iter().find(|a| a.is_ipv6() == want_v6)
            && socket.send_to(&req, target).is_ok()
        {
            sent += 1;
        }
    }
    if sent == 0 {
        return None;
    }
    let prev_timeout = socket.read_timeout().ok().flatten();
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 512];
    let mut found = None;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if socket
            .set_read_timeout(Some(rem.min(Duration::from_millis(250))))
            .is_err()
        {
            break;
        }
        match socket.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(addr) = parse_binding_response(&buf[..n], txid) {
                    found = Some(addr);
                    break;
                }
            }
            Err(_) => continue,
        }
    }
    let _ = socket.set_read_timeout(prev_timeout);
    found
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    fn build_xor_response(txid: [u8; 12], peer: SocketAddr) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&BINDING_RESPONSE.to_be_bytes());
        match peer {
            SocketAddr::V4(v4) => {
                out.extend_from_slice(&12u16.to_be_bytes());
                out.extend_from_slice(&MAGIC_BYTES);
                out.extend_from_slice(&txid);
                out.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
                out.extend_from_slice(&8u16.to_be_bytes());
                out.push(0);
                out.push(0x01);
                let xport = v4.port() ^ (MAGIC_COOKIE >> 16) as u16;
                out.extend_from_slice(&xport.to_be_bytes());
                let ip = v4.ip().octets();
                for i in 0..4 {
                    out.push(ip[i] ^ MAGIC_BYTES[i]);
                }
            }
            SocketAddr::V6(v6) => {
                out.extend_from_slice(&24u16.to_be_bytes());
                out.extend_from_slice(&MAGIC_BYTES);
                out.extend_from_slice(&txid);
                out.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
                out.extend_from_slice(&20u16.to_be_bytes());
                out.push(0);
                out.push(0x02);
                let xport = v6.port() ^ (MAGIC_COOKIE >> 16) as u16;
                out.extend_from_slice(&xport.to_be_bytes());
                let ip = v6.ip().octets();
                for i in 0..4 {
                    out.push(ip[i] ^ MAGIC_BYTES[i]);
                }
                for i in 0..12 {
                    out.push(ip[4 + i] ^ txid[i]);
                }
            }
        }
        out
    }

    #[test]
    fn stun_roundtrip_with_local_mock_server() {
        let server = UdpSocket::bind("127.0.0.1:0").expect("bind mock stun");
        let server_addr = server.local_addr().expect("addr").to_string();
        let h = thread::spawn(move || {
            let mut buf = [0u8; 128];
            let (n, src) = server.recv_from(&mut buf).expect("recv req");
            assert_eq!(n, 20);
            let mut txid = [0u8; 12];
            txid.copy_from_slice(&buf[8..20]);
            let resp = build_xor_response(txid, src);
            let _ = server.send_to(&resp, src);
        });
        let client = UdpSocket::bind("127.0.0.1:0").expect("bind client");
        let expected = client.local_addr().expect("client addr");
        let got = discover_reflexive_with_servers(
            &client,
            &[server_addr.as_str()],
            Duration::from_secs(2),
        );
        h.join().expect("server thread");
        assert_eq!(got, Some(expected));
    }

    #[test]
    fn parse_ipv6_xor_mapped_address() {
        let txid = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let v6: SocketAddr = "[240e:1234::5678]:47899".parse().expect("v6");
        let resp = build_xor_response(txid, v6);
        assert_eq!(parse_binding_response(&resp, txid), Some(v6));
        assert_eq!(parse_binding_response(&resp, [0u8; 12]), None);
    }
}
