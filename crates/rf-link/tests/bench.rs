//! 无 `criterion` 轻量级传输/加密性能基准（通过 `cargo xtask bench` 以 release 模式运行）。

use std::io::{Cursor, Read, Write};
use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use rf_link::{
    ChannelKind, Identity, LinkEvent, Listener, QuicListener, SmRole, SmSessionKeys, SmStream,
    connect, quic_connect,
};

#[test]
#[ignore = "性能基准：请通过 cargo xtask bench 运行"]
fn bench_tls_sm_and_quic_loopback() {
    let srv_id = Identity::generate().unwrap();
    let cli_id = Identity::generate().unwrap();
    let srv_fp = srv_id.fingerprint();

    // 1. TLS 1.3 回环 RTT 与 16 MiB 吞吐
    let listener = Listener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), &srv_id).unwrap();
    let addr = listener.local_addr().unwrap();
    let rtt_iters = 500usize;
    let bulk_chunks = 64usize;
    let chunk_size = 256 * 1024usize;
    let total_bytes = (bulk_chunks * chunk_size) as f64;

    let server_thread = thread::spawn(move || {
        let link = listener.accept(None).unwrap();
        for _ in 0..rtt_iters {
            if let LinkEvent::Frame {
                kind: ChannelKind::Control,
                payload,
            } = link.recv_timeout(Duration::from_secs(5)).unwrap()
            {
                link.send(ChannelKind::Control, payload).unwrap();
            }
        }
        let mut received = 0usize;
        while received < bulk_chunks {
            if let LinkEvent::Frame {
                kind: ChannelKind::Video,
                payload,
            } = link.recv_timeout(Duration::from_secs(10)).unwrap()
            {
                received += 1;
                assert_eq!(payload.len(), chunk_size);
            }
        }
        link.send(ChannelKind::Control, b"done".to_vec()).unwrap();
    });

    let client = connect(&addr.to_string(), &cli_id, Some(srv_fp), None).unwrap();
    let t_rtt = Instant::now();
    for i in 0..rtt_iters {
        client
            .send(ChannelKind::Control, (i as u32).to_be_bytes().to_vec())
            .unwrap();
        let _ = client.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let tls_rtt_us = t_rtt.elapsed().as_secs_f64() * 1_000_000.0 / rtt_iters as f64;

    let payload = vec![0x5Au8; chunk_size];
    let t_tp = Instant::now();
    for _ in 0..bulk_chunks {
        loop {
            match client.send(ChannelKind::Video, payload.clone()) {
                Ok(()) => break,
                Err(_) => thread::yield_now(),
            }
        }
    }
    let _ = client.recv_timeout(Duration::from_secs(10)).unwrap();
    let tls_mb_s = total_bytes / (1024.0 * 1024.0) / t_tp.elapsed().as_secs_f64();
    server_thread.join().unwrap();

    // 2. SmStream (SM4-128-CTR + HMAC-SM3) 16 MiB 加解密吞吐（内存 Cursor）
    let shared = [0x11u8; 32];
    let transcript = [0x22u8; 32];
    let c_keys = SmSessionKeys::derive(&shared, &transcript, SmRole::Client);
    let s_keys = SmSessionKeys::derive(&shared, &transcript, SmRole::Server);
    let plain = vec![0xA5u8; 64 * 1024];
    let sm_chunks = 256usize; // 16 MiB
    let t_sm_enc = Instant::now();
    let mut writer = SmStream::new(
        Cursor::new(Vec::with_capacity(sm_chunks * (64 * 1024 + 64))),
        c_keys,
    );
    for _ in 0..sm_chunks {
        writer.write_all(&plain).unwrap();
    }
    writer.flush().unwrap();
    let wire = writer.into_inner().into_inner();
    let sm_enc_mb_s =
        (sm_chunks * plain.len()) as f64 / (1024.0 * 1024.0) / t_sm_enc.elapsed().as_secs_f64();

    let t_sm_dec = Instant::now();
    let mut reader = SmStream::new(Cursor::new(wire), s_keys);
    let mut sink = vec![0u8; plain.len()];
    for _ in 0..sm_chunks {
        reader.read_exact(&mut sink).unwrap();
    }
    let sm_dec_mb_s =
        (sm_chunks * plain.len()) as f64 / (1024.0 * 1024.0) / t_sm_dec.elapsed().as_secs_f64();

    // 3. quinn-proto QUIC 回环 RTT 与 8 MiB 吞吐
    let q_listener =
        QuicListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), &srv_id).unwrap();
    let q_addr = q_listener.local_addr();
    let q_rtt_iters = 50usize;
    let q_chunks = 32usize;
    let q_srv = thread::spawn(move || {
        let conn = q_listener.accept_timeout(Duration::from_secs(5)).unwrap();
        for _ in 0..q_rtt_iters {
            let msg = conn.recv_timeout(Duration::from_secs(5)).unwrap();
            conn.send(&msg).unwrap();
        }
        for _ in 0..q_chunks {
            let msg = conn.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(msg.len(), chunk_size);
        }
        conn.send(b"ok").unwrap();
        let _ = conn.recv_timeout(Duration::from_secs(2));
    });
    let q_cli = quic_connect(q_addr, &cli_id, Some(srv_fp), Duration::from_secs(5)).unwrap();
    let t_qrtt = Instant::now();
    for i in 0..q_rtt_iters {
        q_cli.send(&(i as u32).to_be_bytes()).unwrap();
        let _ = q_cli.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let quic_rtt_ms = t_qrtt.elapsed().as_secs_f64() * 1000.0 / q_rtt_iters as f64;
    let t_qtp = Instant::now();
    for _ in 0..q_chunks {
        q_cli.send(&payload).unwrap();
    }
    let _ = q_cli.recv_timeout(Duration::from_secs(10)).unwrap();
    let quic_mb_s =
        (q_chunks * chunk_size) as f64 / (1024.0 * 1024.0) / t_qtp.elapsed().as_secs_f64();
    q_cli.close();
    q_srv.join().unwrap();

    println!("[bench] TLS 1.3 loopback: RTT={tls_rtt_us:.1} us  throughput={tls_mb_s:.1} MiB/s");
    println!("[bench] SmStream (SM4-CTR+HMAC-SM3): enc={sm_enc_mb_s:.1} MiB/s  dec={sm_dec_mb_s:.1} MiB/s");
    println!("[bench] QUIC (quinn-proto) loopback: RTT={quic_rtt_ms:.2} ms  throughput={quic_mb_s:.1} MiB/s");
}
