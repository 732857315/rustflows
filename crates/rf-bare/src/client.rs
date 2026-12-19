//! 宿主机侧 `rf-bare` 加密控制端驱动（`#[cfg(feature = "std")]`）与 `#![no_std]` 双工环形管道。
//!
//! 宿主机（`rustflows daemon` / `rustflows mcp` / `rustflows bridge` / `rustflows ctl`）
//! 可通过 [`BareHostClient`] 直接与任意 UART 串口、TCP 网关、Unix 管道或内存中的无 OS 裸机节点通信。

use crate::node::BareTransport;

/// 固定容量的 `#![no_std]` 内存字节队列（供无 OS 双向回环测试与嵌入式中断桥接）。
#[derive(Debug)]
pub struct ByteRing<const N: usize> {
    buf: [u8; N],
    head: usize,
    tail: usize,
    len: usize,
}

impl<const N: usize> Default for ByteRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> ByteRing<N> {
    /// 创建空环形队列。
    pub const fn new() -> Self {
        Self {
            buf: [0u8; N],
            head: 0,
            tail: 0,
            len: 0,
        }
    }

    /// 写入字节，返回实际写入长度。
    pub fn push_slice(&mut self, data: &[u8]) -> usize {
        let mut written = 0;
        for &b in data {
            if self.len >= N {
                break;
            }
            self.buf[self.tail] = b;
            self.tail = (self.tail + 1) % N;
            self.len += 1;
            written += 1;
        }
        written
    }

    /// 读出字节，返回实际读出长度。
    pub fn pop_slice(&mut self, out: &mut [u8]) -> usize {
        let mut read = 0;
        for slot in out.iter_mut() {
            if self.len == 0 {
                break;
            }
            *slot = self.buf[self.head];
            self.head = (self.head + 1) % N;
            self.len -= 1;
            read += 1;
        }
        read
    }

    /// 当前已缓冲字节数。
    pub const fn len(&self) -> usize {
        self.len
    }

    /// 是否为空。
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// 将两条 [`ByteRing`] 封装为裸机侧 [`BareTransport`]。
#[derive(Debug)]
pub struct RingTransport<'a, const N: usize> {
    /// 宿主发给裸机的接收队列。
    pub rx: &'a mut ByteRing<N>,
    /// 裸机发给宿主的发送队列。
    pub tx: &'a mut ByteRing<N>,
}

impl<const N: usize> BareTransport for RingTransport<'_, N> {
    fn poll_rx(&mut self, buf: &mut [u8]) -> usize {
        self.rx.pop_slice(buf)
    }

    fn poll_tx(&mut self, data: &[u8]) -> usize {
        self.tx.push_slice(data)
    }
}

#[cfg(feature = "std")]
mod host {
    use std::borrow::ToOwned;
    use std::io::{self, Read, Write};
    use std::string::{String, ToString};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use std::vec::Vec;

    use sha2::{Digest, Sha256};

    use crate::cobs::{CobsDecoder, encode_frame};
    use crate::crypto::{
        BareCipher, BareFingerprint, BareKeypair, CRYPTO_OVERHEAD, HANDSHAKE_RESP_LEN,
        client_finish, client_initiate,
    };
    use crate::protocol::{
        BareCaps, BareHidReport, CMD_ERR, CMD_FB_DATA, CMD_FB_READ, CMD_GPIO_READ,
        CMD_GPIO_STATE, CMD_GPIO_WRITE, CMD_HID_ACK, CMD_HID_INJECT, CMD_INFO_REQ, CMD_INFO_RESP,
        CMD_MEM_ACK, CMD_MEM_DATA, CMD_MEM_READ, CMD_MEM_WRITE, CMD_MONITOR_EXEC, CMD_MONITOR_RESP,
        CMD_PING, CMD_PONG, CMD_POWER_RESET, CMD_SERIAL_RX, CMD_SERIAL_TX, OP_ENCRYPTED, OP_ERROR,
        OP_HANDSHAKE_INIT, OP_HANDSHAKE_RESP, OP_PROBE_REQ, OP_PROBE_RESP, decode_device_info,
    };

    const HOST_BUF: usize = 2048;

    /// 宿主机探测到的裸机设备信息（owned 版本）。
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct BareDeviceSummary {
        /// 协议版本。
        pub version: u8,
        /// 设备名称。
        pub name: String,
        /// 架构。
        pub arch: String,
        /// 固件版本。
        pub firmware: String,
        /// 32 字节 X25519 静态公钥。
        pub static_pub: [u8; 32],
        /// 设备 32 字节公钥指纹。
        pub fingerprint: BareFingerprint,
        /// 支持的能力位图。
        pub caps: BareCaps,
        /// 帧缓冲宽。
        pub fb_width: u16,
        /// 帧缓冲高。
        pub fb_height: u16,
    }

    /// 宿主机侧 `rf-bare` 错误。
    #[derive(Debug)]
    pub enum HostError {
        /// 底层 IO 错误。
        Io(io::Error),
        /// 协议或认证失败。
        Protocol(String),
        /// 等待对端回包超时。
        Timeout,
    }

    impl core::fmt::Display for HostError {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            match self {
                HostError::Io(e) => write!(f, "IO 错误：{e}"),
                HostError::Protocol(m) => write!(f, "裸机协议错误：{m}"),
                HostError::Timeout => write!(f, "等待裸机设备响应超时"),
            }
        }
    }

    impl std::error::Error for HostError {}

    impl From<io::Error> for HostError {
        fn from(value: io::Error) -> Self {
            HostError::Io(value)
        }
    }

    fn host_entropy(tag: u64) -> [u8; 48] {
        let mut out = [0u8; 48];
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let inst = Instant::now();
        let mut h1 = Sha256::new();
        h1.update(b"rf-bare-host-ent-1");
        h1.update(now.to_le_bytes());
        h1.update(pid.to_le_bytes());
        h1.update(tag.to_le_bytes());
        h1.update(std::format!("{inst:?}").as_bytes());
        let d1 = h1.finalize();
        out[..32].copy_from_slice(&d1);

        let mut h2 = Sha256::new();
        h2.update(b"rf-bare-host-ent-2");
        h2.update(d1);
        h2.update(now.to_be_bytes());
        let d2 = h2.finalize();
        out[32..48].copy_from_slice(&d2[..16]);
        out
    }

    /// 宿主机加密客户端：支持任意实现 `Read + Write` 的底层通道（串口、TCP、Pipe、内存模拟器）。
    pub struct BareHostClient<S: Read + Write> {
        stream: S,
        decoder: CobsDecoder<HOST_BUF>,
        cipher: Option<BareCipher>,
        granted: BareCaps,
        info: Option<BareDeviceSummary>,
        seq_ent: u64,
    }

    impl<S: Read + Write> core::fmt::Debug for BareHostClient<S> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("BareHostClient")
                .field("authenticated", &self.cipher.is_some())
                .field("granted", &self.granted)
                .field("info", &self.info)
                .finish_non_exhaustive()
        }
    }

    impl<S: Read + Write> BareHostClient<S> {
        /// 在已有流上构造客户端（未握手）。
        pub fn new(stream: S) -> Self {
            Self {
                stream,
                decoder: CobsDecoder::new(),
                cipher: None,
                granted: BareCaps::EMPTY,
                info: None,
                seq_ent: 1,
            }
        }

        /// 访问底层流引用。
        pub fn stream_mut(&mut self) -> &mut S {
            &mut self.stream
        }

        /// 当前授予的能力集。
        pub const fn granted_caps(&self) -> BareCaps {
            self.granted
        }

        /// 已获取的设备信息。
        pub fn device_summary(&self) -> Option<&BareDeviceSummary> {
            self.info.as_ref()
        }

        /// 当前会话 6 位短认证码。
        pub fn sas_code(&self) -> Option<u32> {
            self.cipher.as_ref().map(BareCipher::sas_code)
        }

        /// 对端已认证指纹。
        pub fn peer_fingerprint(&self) -> Option<BareFingerprint> {
            self.cipher.as_ref().map(BareCipher::peer_fingerprint)
        }

        fn write_frame(&mut self, payload: &[u8]) -> Result<(), HostError> {
            let mut wire = [0u8; HOST_BUF];
            let n = encode_frame(payload, &mut wire)
                .map_err(|e| HostError::Protocol(std::format!("COBS 编码失败：{e:?}")))?;
            self.stream.write_all(&wire[..n])?;
            self.stream.flush()?;
            Ok(())
        }

        fn read_frame(&mut self, timeout: Duration) -> Result<Vec<u8>, HostError> {
            let deadline = Instant::now() + timeout;
            let mut decoded = [0u8; HOST_BUF];
            let mut byte = [0u8; 1];
            loop {
                if Instant::now() >= deadline {
                    return Err(HostError::Timeout);
                }
                match self.stream.read(&mut byte) {
                    Ok(0) => {
                        return Err(HostError::Protocol("底层传输已关闭".to_owned()));
                    }
                    Ok(_) => match self.decoder.push(byte[0], &mut decoded) {
                        Ok(Some(n)) => return Ok(decoded[..n].to_vec()),
                        Ok(None) => {}
                        Err(_) => {}
                    },
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::Interrupted
                        ) =>
                    {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(e) => return Err(HostError::Io(e)),
                }
            }
        }

        /// 发送明文探测包以发现裸机设备名称、静态公钥、指纹与能力。
        pub fn probe(&mut self, timeout: Duration) -> Result<BareDeviceSummary, HostError> {
            self.write_frame(&[OP_PROBE_REQ])?;
            let frame = self.read_frame(timeout)?;
            if frame.first().copied() != Some(OP_PROBE_RESP) {
                return Err(HostError::Protocol("未收到预期的 PROBE_RESP".to_owned()));
            }
            let dec = decode_device_info(&frame[1..])
                .ok_or_else(|| HostError::Protocol("PROBE_RESP 格式无效".to_owned()))?;
            let summary = BareDeviceSummary {
                version: dec.version,
                name: dec.info.name.to_owned(),
                arch: dec.info.arch.to_owned(),
                firmware: dec.info.firmware.to_owned(),
                static_pub: dec.static_pub,
                fingerprint: BareFingerprint::of_public_key(&dec.static_pub),
                caps: dec.info.caps,
                fb_width: dec.info.fb_width,
                fb_height: dec.info.fb_height,
            };
            self.info = Some(summary.clone());
            Ok(summary)
        }

        /// 执行探测 + 1-RTT X25519 双向认证握手（可固定预期对端指纹）。
        pub fn connect(
            &mut self,
            client_id: &BareKeypair,
            expected_fp: Option<BareFingerprint>,
            timeout: Duration,
        ) -> Result<BareDeviceSummary, HostError> {
            let summary = self.probe(timeout)?;
            if let Some(exp) = expected_fp
                && !summary.fingerprint.ct_eq(&exp)
            {
                return Err(HostError::Protocol(
                    "裸机设备公钥指纹与预期不符，已拒绝连接".to_owned(),
                ));
            }
            self.seq_ent = self.seq_ent.wrapping_add(1);
            let ent = host_entropy(self.seq_ent);
            let mut eph_seed = [0u8; 32];
            let mut salt = [0u8; 16];
            eph_seed.copy_from_slice(&ent[0..32]);
            salt.copy_from_slice(&ent[32..48]);

            let (init_bytes, pending) =
                client_initiate(client_id, summary.static_pub, eph_seed, salt);
            let mut wire_init = Vec::with_capacity(1 + init_bytes.len());
            wire_init.push(OP_HANDSHAKE_INIT);
            wire_init.extend_from_slice(&init_bytes);
            self.write_frame(&wire_init)?;

            let resp = self.read_frame(timeout)?;
            if resp.first().copied() == Some(OP_ERROR) {
                return Err(HostError::Protocol(std::format!(
                    "裸机拒绝握手（错误码 {}）",
                    resp.get(1).copied().unwrap_or(0)
                )));
            }
            if resp.first().copied() != Some(OP_HANDSHAKE_RESP)
                || resp.len() != 1 + HANDSHAKE_RESP_LEN
            {
                return Err(HostError::Protocol("握手响应格式无效".to_owned()));
            }
            let (granted, cipher) =
                client_finish(client_id, pending, expected_fp, &resp[1..]).map_err(|e| {
                    HostError::Protocol(std::format!("握手认证失败：{e:?}"))
                })?;
            self.granted = BareCaps(granted);
            self.cipher = Some(cipher);
            Ok(summary)
        }

        fn rpc(&mut self, plaintext: &[u8], timeout: Duration) -> Result<Vec<u8>, HostError> {
            let mut sealed = [0u8; HOST_BUF];
            let sealed_len = {
                let cipher = self
                    .cipher
                    .as_mut()
                    .ok_or_else(|| HostError::Protocol("尚未完成握手认证".to_owned()))?;
                sealed[0] = OP_ENCRYPTED;
                1 + cipher
                    .seal(plaintext, &mut sealed[1..])
                    .map_err(|e| HostError::Protocol(std::format!("加密失败：{e:?}")))?
            };
            self.write_frame(&sealed[..sealed_len])?;
            let resp = self.read_frame(timeout)?;
            if resp.first().copied() != Some(OP_ENCRYPTED) || resp.len() < 1 + CRYPTO_OVERHEAD {
                return Err(HostError::Protocol("收到非加密或损坏响应".to_owned()));
            }
            let mut plain = [0u8; HOST_BUF];
            let n = {
                let cipher = self
                    .cipher
                    .as_mut()
                    .ok_or_else(|| HostError::Protocol("会话不存在".to_owned()))?;
                cipher
                    .open(&resp[1..], &mut plain)
                    .map_err(|e| HostError::Protocol(std::format!("解密失败：{e:?}")))?
            };
            if n >= 2 && plain[0] == CMD_ERR {
                let msg = core::str::from_utf8(&plain[2..n]).unwrap_or("error");
                return Err(HostError::Protocol(std::format!(
                    "裸机返回错误（{}）：{msg}",
                    plain[1]
                )));
            }
            Ok(plain[..n].to_vec())
        }

        /// 端到端加密 Ping 并校验回显。
        pub fn ping(&mut self, token: &[u8], timeout: Duration) -> Result<Vec<u8>, HostError> {
            let mut req = Vec::with_capacity(1 + token.len());
            req.push(CMD_PING);
            req.extend_from_slice(token);
            let resp = self.rpc(&req, timeout)?;
            if resp.first().copied() != Some(CMD_PONG) {
                return Err(HostError::Protocol("未收到 PONG".to_owned()));
            }
            Ok(resp[1..].to_vec())
        }

        /// 在加密会话内重新获取完整设备信息。
        pub fn info(&mut self, timeout: Duration) -> Result<BareDeviceSummary, HostError> {
            let resp = self.rpc(&[CMD_INFO_REQ], timeout)?;
            if resp.first().copied() != Some(CMD_INFO_RESP) {
                return Err(HostError::Protocol("未收到 INFO_RESP".to_owned()));
            }
            let dec = decode_device_info(&resp[1..])
                .ok_or_else(|| HostError::Protocol("INFO_RESP 格式无效".to_owned()))?;
            let summary = BareDeviceSummary {
                version: dec.version,
                name: dec.info.name.to_owned(),
                arch: dec.info.arch.to_owned(),
                firmware: dec.info.firmware.to_owned(),
                static_pub: dec.static_pub,
                fingerprint: BareFingerprint::of_public_key(&dec.static_pub),
                caps: dec.info.caps,
                fb_width: dec.info.fb_width,
                fb_height: dec.info.fb_height,
            };
            self.info = Some(summary.clone());
            Ok(summary)
        }

        /// 串口收发：写入可选字节并读回裸机当前输出缓冲。
        pub fn serial_exchange(
            &mut self,
            tx: &[u8],
            timeout: Duration,
        ) -> Result<Vec<u8>, HostError> {
            let mut req = Vec::with_capacity(1 + tx.len());
            req.push(CMD_SERIAL_TX);
            req.extend_from_slice(tx);
            let resp = self.rpc(&req, timeout)?;
            if resp.first().copied() != Some(CMD_SERIAL_RX) {
                return Err(HostError::Protocol("未收到 SERIAL_RX".to_owned()));
            }
            Ok(resp[1..].to_vec())
        }

        /// 发送串口字节并循环轮询直到累积输出包含 `expect` 子串或超时。
        pub fn serial_expect(
            &mut self,
            tx: &[u8],
            expect: &str,
            timeout: Duration,
        ) -> Result<String, HostError> {
            let deadline = Instant::now() + timeout;
            let mut acc = self.serial_exchange(tx, timeout)?;
            loop {
                let text = String::from_utf8_lossy(&acc).into_owned();
                if expect.is_empty() || text.contains(expect) {
                    return Ok(text);
                }
                if Instant::now() >= deadline {
                    return Err(HostError::Timeout);
                }
                let remain = deadline.saturating_duration_since(Instant::now());
                let chunk = self.serial_exchange(&[], remain.min(Duration::from_millis(200)))?;
                acc.extend_from_slice(&chunk);
                if chunk.is_empty() {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
        }

        /// 读取 GPIO 引脚电平。
        pub fn gpio_read(&mut self, pin: u16, timeout: Duration) -> Result<bool, HostError> {
            let pb = pin.to_le_bytes();
            let resp = self.rpc(&[CMD_GPIO_READ, pb[0], pb[1]], timeout)?;
            if resp.first().copied() != Some(CMD_GPIO_STATE) || resp.len() < 4 {
                return Err(HostError::Protocol("未收到 GPIO_STATE".to_owned()));
            }
            Ok(resp[3] != 0)
        }

        /// 写入 GPIO 引脚电平。
        pub fn gpio_write(
            &mut self,
            pin: u16,
            high: bool,
            timeout: Duration,
        ) -> Result<bool, HostError> {
            let pb = pin.to_le_bytes();
            let resp = self.rpc(&[CMD_GPIO_WRITE, pb[0], pb[1], u8::from(high)], timeout)?;
            if resp.first().copied() != Some(CMD_GPIO_STATE) || resp.len() < 4 {
                return Err(HostError::Protocol("未收到 GPIO_STATE".to_owned()));
            }
            Ok(resp[3] != 0)
        }

        /// 注入原始 USB-HID 报告。
        pub fn hid_inject(
            &mut self,
            report: BareHidReport,
            timeout: Duration,
        ) -> Result<(), HostError> {
            let encoded = report.encode();
            let mut req = [0u8; 10];
            req[0] = CMD_HID_INJECT;
            req[1..10].copy_from_slice(&encoded);
            let resp = self.rpc(&req, timeout)?;
            if resp.first().copied() != Some(CMD_HID_ACK) {
                return Err(HostError::Protocol("未收到 HID_ACK".to_owned()));
            }
            Ok(())
        }

        /// 读取裸机内存 / MMIO 寄存器。
        pub fn mem_read(
            &mut self,
            addr: u64,
            len: u16,
            timeout: Duration,
        ) -> Result<Vec<u8>, HostError> {
            let mut req = [0u8; 11];
            req[0] = CMD_MEM_READ;
            req[1..9].copy_from_slice(&addr.to_le_bytes());
            req[9..11].copy_from_slice(&len.to_le_bytes());
            let resp = self.rpc(&req, timeout)?;
            if resp.first().copied() != Some(CMD_MEM_DATA) || resp.len() < 9 {
                return Err(HostError::Protocol("未收到 MEM_DATA".to_owned()));
            }
            Ok(resp[9..].to_vec())
        }

        /// 写入裸机内存 / MMIO 寄存器，返回实际写入字节数。
        pub fn mem_write(
            &mut self,
            addr: u64,
            data: &[u8],
            timeout: Duration,
        ) -> Result<u16, HostError> {
            let mut req = Vec::with_capacity(9 + data.len());
            req.push(CMD_MEM_WRITE);
            req.extend_from_slice(&addr.to_le_bytes());
            req.extend_from_slice(data);
            let resp = self.rpc(&req, timeout)?;
            if resp.first().copied() != Some(CMD_MEM_ACK) || resp.len() < 3 {
                return Err(HostError::Protocol("未收到 MEM_ACK".to_owned()));
            }
            Ok(u16::from_le_bytes([resp[1], resp[2]]))
        }

        /// 读取裸机帧缓冲分片。
        pub fn framebuffer_read(
            &mut self,
            offset: u32,
            len: u16,
            timeout: Duration,
        ) -> Result<Vec<u8>, HostError> {
            let mut req = [0u8; 7];
            req[0] = CMD_FB_READ;
            req[1..5].copy_from_slice(&offset.to_le_bytes());
            req[5..7].copy_from_slice(&len.to_le_bytes());
            let resp = self.rpc(&req, timeout)?;
            if resp.first().copied() != Some(CMD_FB_DATA) || resp.len() < 5 {
                return Err(HostError::Protocol("未收到 FB_DATA".to_owned()));
            }
            Ok(resp[5..].to_vec())
        }

        /// 执行固件监视器命令并返回 UTF-8 文本响应。
        pub fn monitor_exec(&mut self, cmd: &str, timeout: Duration) -> Result<String, HostError> {
            let mut req = Vec::with_capacity(1 + cmd.len());
            req.push(CMD_MONITOR_EXEC);
            req.extend_from_slice(cmd.as_bytes());
            let resp = self.rpc(&req, timeout)?;
            if resp.first().copied() != Some(CMD_MONITOR_RESP) {
                return Err(HostError::Protocol("未收到 MONITOR_RESP".to_owned()));
            }
            Ok(String::from_utf8_lossy(&resp[1..]).to_string())
        }

        /// 触发硬件复位。
        pub fn reset(&mut self, hard: bool, timeout: Duration) -> Result<(), HostError> {
            let resp = self.rpc(&[CMD_POWER_RESET, u8::from(hard)], timeout)?;
            if resp.first().copied() != Some(CMD_PONG) {
                return Err(HostError::Protocol("未收到复位确认".to_owned()));
            }
            Ok(())
        }
    }
}

#[cfg(feature = "std")]
pub use host::{BareDeviceSummary, BareHostClient, HostError};
