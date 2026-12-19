//! 无操作系统裸机服务端状态机（`BareNode`）与硬件抽象层（`BareHal` / `VirtualBareHal`）。
//!
//! 全部数据结构均在栈/静态内存上定长分配，零堆分配、零 `unsafe`、零系统时钟依赖，
//! 可直接运行在 ARM Cortex-M、RISC-V、AVR/ESP32/RP2040 裸机主循环、中断回调或 WebAssembly 中。

use crate::cobs::{CobsDecoder, encode_frame};
use crate::crypto::{
    BareCipher, BareFingerprint, BareKeypair, CRYPTO_OVERHEAD, HANDSHAKE_INIT_LEN, node_respond,
};
use crate::protocol::{
    BareCaps, BareDeviceInfo, BareHidReport, CMD_ERR, CMD_FB_DATA, CMD_FB_READ, CMD_GPIO_READ,
    CMD_GPIO_STATE, CMD_GPIO_WRITE, CMD_HID_ACK, CMD_HID_INJECT, CMD_INFO_REQ, CMD_INFO_RESP,
    CMD_MEM_ACK, CMD_MEM_DATA, CMD_MEM_READ, CMD_MEM_WRITE, CMD_MONITOR_EXEC, CMD_MONITOR_RESP,
    CMD_PING, CMD_PONG, CMD_POWER_RESET, CMD_SERIAL_RX, CMD_SERIAL_TX, OP_ENCRYPTED, OP_ERROR,
    OP_HANDSHAKE_INIT, OP_HANDSHAKE_RESP, OP_PROBE_REQ, OP_PROBE_RESP, encode_device_info,
};

/// 裸机无边界字节传输接口（UART / SPI / USB-CDC / BLE / TCP / WASM Ring）。
pub trait BareTransport {
    /// 非阻塞读取可用字节到 `buf`，返回实际读取字节数（0 表示当前无新字节）。
    fn poll_rx(&mut self, buf: &mut [u8]) -> usize;
    /// 发送字节切片，返回实际写入的字节数。
    fn poll_tx(&mut self, data: &[u8]) -> usize;
}

/// 裸机硬件抽象层：任意单片机、FPGA 软核或纯硬件桥接器按需实现所支持的能力即可。
pub trait BareHal {
    /// 返回设备元数据与支持的能力位图。
    fn device_info(&self) -> BareDeviceInfo<'_>;

    /// 向裸机串口 / 调试控制台写入主机发来的字节，返回已接受字节数。
    fn serial_write(&mut self, _data: &[u8]) -> usize {
        0
    }

    /// 从裸机串口 / 调试控制台读出待发往主机的字节。
    fn serial_read(&mut self, _out: &mut [u8]) -> usize {
        0
    }

    /// 读取 GPIO 引脚电平（`Some(true)` 为高电平，`None` 表示引脚不存在）。
    fn gpio_read(&mut self, _pin: u16) -> Option<bool> {
        None
    }

    /// 设置 GPIO 引脚电平（返回是否成功）。
    fn gpio_write(&mut self, _pin: u16, _high: bool) -> bool {
        false
    }

    /// 注入原始 USB-HID 报告（驱动 BIOS / 无 OS 目标键鼠）。
    fn hid_inject(&mut self, _report: BareHidReport) -> bool {
        false
    }

    /// 读取裸机内存或 MMIO 寄存器区间，返回实际读取字节数。
    fn mem_read(&mut self, _addr: u64, _out: &mut [u8]) -> usize {
        0
    }

    /// 写入裸机内存或 MMIO 寄存器区间，返回实际写入字节数。
    fn mem_write(&mut self, _addr: u64, _data: &[u8]) -> usize {
        0
    }

    /// 从帧缓冲偏移 `offset` 处读取最多 `out.len()` 字节（单色 1bpp 或板级约定格式）。
    fn framebuffer_read(&mut self, _offset: u32, _out: &mut [u8]) -> usize {
        0
    }

    /// 执行无操作系统固件监视器命令，把文本结果写入 `out` 并返回字节数。
    fn monitor_exec(&mut self, _cmd: &str, _out: &mut [u8]) -> usize {
        0
    }

    /// 触发硬件软复位或硬复位（`hard = true` 表示断电/冷复位）。
    fn reset(&mut self, _hard: bool) -> bool {
        false
    }
}

/// 节点单次 `poll` 事件结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeEvent {
    /// 本次轮询未收到完整帧。
    Idle,
    /// 已回复明文设备探测。
    Probed,
    /// 新控制端完成双向认证并建立加密会话。
    SessionOpened {
        /// 对端公钥指纹。
        peer: BareFingerprint,
        /// 6 位短认证码。
        sas: u32,
        /// 授予的能力位图。
        granted_caps: u64,
    },
    /// 处理了一条已认证加密命令。
    CommandHandled(u8),
    /// 拒绝了未授权、校验失败或损坏的帧。
    Rejected,
}

/// 无操作系统裸机协议节点（固定缓冲 `BUF`，默认 1024 字节，零堆分配）。
pub struct BareNode<const BUF: usize = 1024> {
    identity: BareKeypair,
    pinned_client: Option<BareFingerprint>,
    capability_ceiling: BareCaps,
    decoder: CobsDecoder<BUF>,
    cipher: Option<BareCipher>,
    granted: BareCaps,
    rx_frame: [u8; BUF],
    work_plain: [u8; BUF],
    work_reply: [u8; BUF],
    work_sealed: [u8; BUF],
    tx_wire: [u8; BUF],
    tx_len: usize,
    tx_sent: usize,
}

impl<const BUF: usize> core::fmt::Debug for BareNode<BUF> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BareNode")
            .field("fingerprint", &self.identity.fingerprint())
            .field("authenticated", &self.cipher.is_some())
            .field("granted", &self.granted)
            .finish_non_exhaustive()
    }
}

impl<const BUF: usize> BareNode<BUF> {
    /// 创建裸机节点；可选绑定唯一信任的控制端公钥指纹（`None` 时允许首次配对）。
    pub fn new(
        identity: BareKeypair,
        pinned_client: Option<BareFingerprint>,
        capability_ceiling: BareCaps,
    ) -> Self {
        Self {
            identity,
            pinned_client,
            capability_ceiling,
            decoder: CobsDecoder::new(),
            cipher: None,
            granted: BareCaps::EMPTY,
            rx_frame: [0u8; BUF],
            work_plain: [0u8; BUF],
            work_reply: [0u8; BUF],
            work_sealed: [0u8; BUF],
            tx_wire: [0u8; BUF],
            tx_len: 0,
            tx_sent: 0,
        }
    }

    /// 本机 32 字节公钥指纹。
    pub fn fingerprint(&self) -> BareFingerprint {
        self.identity.fingerprint()
    }

    /// 是否存在已认证的加密会话。
    pub fn is_authenticated(&self) -> bool {
        self.cipher.is_some()
    }

    /// 当前会话的 6 位短认证码。
    pub fn sas_code(&self) -> Option<u32> {
        self.cipher.as_ref().map(BareCipher::sas_code)
    }

    /// 主动断开并清除当前加密会话。
    pub fn disconnect(&mut self) {
        self.cipher = None;
        self.granted = BareCaps::EMPTY;
    }

    fn flush_tx<T: BareTransport>(&mut self, transport: &mut T) {
        while self.tx_sent < self.tx_len {
            let n = transport.poll_tx(&self.tx_wire[self.tx_sent..self.tx_len]);
            if n == 0 {
                break;
            }
            self.tx_sent += n;
        }
        if self.tx_sent >= self.tx_len {
            self.tx_len = 0;
            self.tx_sent = 0;
        }
    }

    fn queue_raw_frame<T: BareTransport>(&mut self, transport: &mut T, payload: &[u8]) {
        if let Ok(n) = encode_frame(payload, &mut self.tx_wire) {
            self.tx_len = n;
            self.tx_sent = 0;
            self.flush_tx(transport);
        }
    }

    fn queue_encrypted_reply<T: BareTransport>(&mut self, transport: &mut T, plain_len: usize) {
        let Some(cipher) = &mut self.cipher else {
            return;
        };
        if BUF < 1 + plain_len + CRYPTO_OVERHEAD {
            return;
        }
        self.work_sealed[0] = OP_ENCRYPTED;
        let Ok(sealed_len) = cipher.seal(
            &self.work_reply[..plain_len],
            &mut self.work_sealed[1..],
        ) else {
            return;
        };
        let total = 1 + sealed_len;
        if let Ok(wire_n) = encode_frame(&self.work_sealed[..total], &mut self.tx_wire) {
            self.tx_len = wire_n;
            self.tx_sent = 0;
            self.flush_tx(transport);
        }
    }

    /// 在裸机主循环中非阻塞推进一次收发与协议处理。
    ///
    /// `fill_entropy` 由调用方提供硬件 TRNG / ADC 抖动 / 系统随机数来填充 48 字节临时握手熵。
    pub fn poll<T, H, E>(
        &mut self,
        transport: &mut T,
        hal: &mut H,
        mut fill_entropy: E,
    ) -> NodeEvent
    where
        T: BareTransport,
        H: BareHal,
        E: FnMut(&mut [u8; 48]),
    {
        self.flush_tx(transport);
        if self.tx_len > 0 {
            return NodeEvent::Idle;
        }

        let mut chunk = [0u8; 64];
        let got = transport.poll_rx(&mut chunk);
        if got == 0 {
            return NodeEvent::Idle;
        }

        let mut last_event = NodeEvent::Idle;
        for &byte in &chunk[..got] {
            match self.decoder.push(byte, &mut self.rx_frame) {
                Ok(Some(frame_len)) => {
                    last_event = self.handle_frame(frame_len, transport, hal, &mut fill_entropy);
                }
                Ok(None) => {}
                Err(_) => {
                    last_event = NodeEvent::Rejected;
                }
            }
        }
        last_event
    }

    fn handle_frame<T, H, E>(
        &mut self,
        frame_len: usize,
        transport: &mut T,
        hal: &mut H,
        fill_entropy: &mut E,
    ) -> NodeEvent
    where
        T: BareTransport,
        H: BareHal,
        E: FnMut(&mut [u8; 48]),
    {
        if frame_len == 0 {
            return NodeEvent::Rejected;
        }
        let op = self.rx_frame[0];
        match op {
            OP_PROBE_REQ => {
                let info = hal.device_info();
                let mut reply = [0u8; 256];
                reply[0] = OP_PROBE_RESP;
                if let Some(n) =
                    encode_device_info(&info, &self.identity.public_bytes(), &mut reply[1..])
                {
                    self.queue_raw_frame(transport, &reply[..1 + n]);
                    return NodeEvent::Probed;
                }
                NodeEvent::Rejected
            }
            OP_HANDSHAKE_INIT => {
                if frame_len != 1 + HANDSHAKE_INIT_LEN {
                    self.queue_raw_frame(transport, &[OP_ERROR, 0x01]);
                    return NodeEvent::Rejected;
                }
                let mut entropy = [0u8; 48];
                fill_entropy(&mut entropy);
                let mut eph_seed = [0u8; 32];
                let mut node_salt = [0u8; 16];
                eph_seed.copy_from_slice(&entropy[0..32]);
                node_salt.copy_from_slice(&entropy[32..48]);

                let granted = hal
                    .device_info()
                    .caps
                    .intersection(self.capability_ceiling);
                match node_respond(
                    &self.identity,
                    self.pinned_client,
                    &self.rx_frame[1..1 + HANDSHAKE_INIT_LEN],
                    eph_seed,
                    node_salt,
                    granted.0,
                ) {
                    Ok((resp_bytes, cipher)) => {
                        let peer = cipher.peer_fingerprint();
                        let sas = cipher.sas_code();
                        self.cipher = Some(cipher);
                        self.granted = granted;
                        let mut out = [0u8; 1 + crate::crypto::HANDSHAKE_RESP_LEN];
                        out[0] = OP_HANDSHAKE_RESP;
                        out[1..].copy_from_slice(&resp_bytes);
                        self.queue_raw_frame(transport, &out);
                        NodeEvent::SessionOpened {
                            peer,
                            sas,
                            granted_caps: granted.0,
                        }
                    }
                    Err(_) => {
                        self.queue_raw_frame(transport, &[OP_ERROR, 0x02]);
                        NodeEvent::Rejected
                    }
                }
            }
            OP_ENCRYPTED => {
                let Some(cipher) = &mut self.cipher else {
                    self.queue_raw_frame(transport, &[OP_ERROR, 0x03]);
                    return NodeEvent::Rejected;
                };
                let Ok(plain_len) = cipher.open(&self.rx_frame[1..frame_len], &mut self.work_plain)
                else {
                    return NodeEvent::Rejected;
                };
                if plain_len == 0 {
                    return NodeEvent::Rejected;
                }
                let cmd = self.work_plain[0];
                let reply_len = self.dispatch_command(cmd, plain_len, hal);
                if reply_len > 0 {
                    self.queue_encrypted_reply(transport, reply_len);
                }
                NodeEvent::CommandHandled(cmd)
            }
            _ => NodeEvent::Rejected,
        }
    }

    fn write_cmd_err(&mut self, code: u8, msg: &[u8]) -> usize {
        self.work_reply[0] = CMD_ERR;
        self.work_reply[1] = code;
        let max_msg = self.work_reply.len().saturating_sub(2);
        let n = msg.len().min(max_msg);
        self.work_reply[2..2 + n].copy_from_slice(&msg[..n]);
        2 + n
    }

    fn dispatch_command<H: BareHal>(&mut self, cmd: u8, plain_len: usize, hal: &mut H) -> usize {
        let body = &self.work_plain[1..plain_len];
        match cmd {
            CMD_PING => {
                self.work_reply[0] = CMD_PONG;
                let max = self.work_reply.len().saturating_sub(1);
                let n = body.len().min(max);
                self.work_reply[1..1 + n].copy_from_slice(&body[..n]);
                1 + n
            }
            CMD_INFO_REQ => {
                let info = hal.device_info();
                self.work_reply[0] = CMD_INFO_RESP;
                if let Some(n) = encode_device_info(
                    &info,
                    &self.identity.public_bytes(),
                    &mut self.work_reply[1..],
                ) {
                    1 + n
                } else {
                    self.write_cmd_err(1, b"info overflow")
                }
            }
            CMD_SERIAL_TX => {
                if !self.granted.contains(BareCaps::SERIAL) {
                    return self.write_cmd_err(2, b"serial denied");
                }
                if !body.is_empty() {
                    let _ = hal.serial_write(body);
                }
                self.work_reply[0] = CMD_SERIAL_RX;
                let max_read = self
                    .work_reply
                    .len()
                    .saturating_sub(1 + CRYPTO_OVERHEAD + 16);
                let n = hal.serial_read(&mut self.work_reply[1..1 + max_read]);
                1 + n
            }
            CMD_GPIO_READ => {
                if !self.granted.contains(BareCaps::GPIO) {
                    return self.write_cmd_err(2, b"gpio denied");
                }
                if body.len() < 2 {
                    return self.write_cmd_err(3, b"bad gpio pin");
                }
                let pin = u16::from_le_bytes([body[0], body[1]]);
                match hal.gpio_read(pin) {
                    Some(high) => {
                        self.work_reply[0] = CMD_GPIO_STATE;
                        self.work_reply[1..3].copy_from_slice(&pin.to_le_bytes());
                        self.work_reply[3] = u8::from(high);
                        4
                    }
                    None => self.write_cmd_err(4, b"unknown pin"),
                }
            }
            CMD_GPIO_WRITE => {
                if !self.granted.contains(BareCaps::GPIO) {
                    return self.write_cmd_err(2, b"gpio denied");
                }
                if body.len() < 3 {
                    return self.write_cmd_err(3, b"bad gpio write");
                }
                let pin = u16::from_le_bytes([body[0], body[1]]);
                let high = body[2] != 0;
                if hal.gpio_write(pin, high) {
                    self.work_reply[0] = CMD_GPIO_STATE;
                    self.work_reply[1..3].copy_from_slice(&pin.to_le_bytes());
                    self.work_reply[3] = u8::from(high);
                    4
                } else {
                    self.write_cmd_err(4, b"gpio write failed")
                }
            }
            CMD_HID_INJECT => {
                if !self.granted.contains(BareCaps::HID) {
                    return self.write_cmd_err(2, b"hid denied");
                }
                let Some(report) = BareHidReport::decode(body) else {
                    return self.write_cmd_err(3, b"bad hid report");
                };
                if hal.hid_inject(report) {
                    self.work_reply[0] = CMD_HID_ACK;
                    self.work_reply[1] = 1;
                    2
                } else {
                    self.write_cmd_err(4, b"hid rejected")
                }
            }
            CMD_MEM_READ => {
                if !self.granted.contains(BareCaps::MEM_READ) {
                    return self.write_cmd_err(2, b"mem_read denied");
                }
                if body.len() < 10 {
                    return self.write_cmd_err(3, b"bad mem_read");
                }
                let addr = u64::from_le_bytes([
                    body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
                ]);
                let want = usize::from(u16::from_le_bytes([body[8], body[9]]));
                let cap = self
                    .work_reply
                    .len()
                    .saturating_sub(9 + CRYPTO_OVERHEAD + 16);
                let len = want.min(cap);
                self.work_reply[0] = CMD_MEM_DATA;
                self.work_reply[1..9].copy_from_slice(&addr.to_le_bytes());
                let got = hal.mem_read(addr, &mut self.work_reply[9..9 + len]);
                9 + got
            }
            CMD_MEM_WRITE => {
                if !self.granted.contains(BareCaps::MEM_WRITE) {
                    return self.write_cmd_err(2, b"mem_write denied");
                }
                if body.len() < 8 {
                    return self.write_cmd_err(3, b"bad mem_write");
                }
                let addr = u64::from_le_bytes([
                    body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
                ]);
                let wrote = hal.mem_write(addr, &body[8..]);
                self.work_reply[0] = CMD_MEM_ACK;
                self.work_reply[1..3].copy_from_slice(&(wrote as u16).to_le_bytes());
                3
            }
            CMD_FB_READ => {
                if !self.granted.contains(BareCaps::FRAMEBUFFER) {
                    return self.write_cmd_err(2, b"fb denied");
                }
                if body.len() < 6 {
                    return self.write_cmd_err(3, b"bad fb_read");
                }
                let offset = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
                let want = usize::from(u16::from_le_bytes([body[4], body[5]]));
                let cap = self
                    .work_reply
                    .len()
                    .saturating_sub(5 + CRYPTO_OVERHEAD + 16);
                let len = want.min(cap);
                self.work_reply[0] = CMD_FB_DATA;
                self.work_reply[1..5].copy_from_slice(&offset.to_le_bytes());
                let got = hal.framebuffer_read(offset, &mut self.work_reply[5..5 + len]);
                5 + got
            }
            CMD_MONITOR_EXEC => {
                if !self.granted.contains(BareCaps::MONITOR) {
                    return self.write_cmd_err(2, b"monitor denied");
                }
                let Ok(cmd_str) = core::str::from_utf8(body) else {
                    return self.write_cmd_err(3, b"non-utf8 monitor cmd");
                };
                self.work_reply[0] = CMD_MONITOR_RESP;
                let cap = self
                    .work_reply
                    .len()
                    .saturating_sub(1 + CRYPTO_OVERHEAD + 16);
                let n = hal.monitor_exec(cmd_str.trim(), &mut self.work_reply[1..1 + cap]);
                1 + n
            }
            CMD_POWER_RESET => {
                if !self.granted.contains(BareCaps::POWER) {
                    return self.write_cmd_err(2, b"power denied");
                }
                let hard = body.first().copied().unwrap_or(0) != 0;
                if hal.reset(hard) {
                    self.work_reply[0] = CMD_PONG;
                    self.work_reply[1] = u8::from(hard);
                    2
                } else {
                    self.write_cmd_err(4, b"reset failed")
                }
            }
            _ => self.write_cmd_err(9, b"unknown cmd"),
        }
    }
}

/// 内置 `#![no_std]` 零堆分配虚拟裸机开发板（16 路 GPIO + UART 环形缓冲 + 1KB RAM/MMIO
/// + 64×32 单色 OLED 帧缓冲 + HID 注入记录 + 固件监视器），可用于无硬件联调、CI 与 AI 测试。
#[derive(Debug)]
pub struct VirtualBareHal {
    name_buf: [u8; 32],
    name_len: usize,
    gpio: [bool; 16],
    mem: [u8; 1024],
    fb: [u8; 256], // 64x32 monochrome 1bpp = 256 bytes
    uart_out: [u8; 512],
    uart_len: usize,
    hid_count: u32,
    last_hid: Option<BareHidReport>,
    resets: u32,
    ticks: u32,
}

impl VirtualBareHal {
    /// 创建虚拟裸机板卡。
    pub fn new(name: &str) -> Self {
        let mut name_buf = [0u8; 32];
        let nb = name.as_bytes();
        let name_len = nb.len().min(name_buf.len());
        name_buf[..name_len].copy_from_slice(&nb[..name_len]);

        // 预填 64x32 单色棋盘/边框图案便于帧缓冲读取验证。
        let mut fb = [0u8; 256];
        for (i, b) in fb.iter_mut().enumerate() {
            *b = if !(8..248).contains(&i) { 0xFF } else { 0xAA };
        }
        let mut hal = Self {
            name_buf,
            name_len,
            gpio: [false; 16],
            mem: [0u8; 1024],
            fb,
            uart_out: [0u8; 512],
            uart_len: 0,
            hid_count: 0,
            last_hid: None,
            resets: 0,
            ticks: 1,
        };
        hal.push_uart(b"RF-BARE-BOOT v1.1 READY\r\n");
        hal
    }

    /// 已收到的 HID 报告总数。
    pub const fn hid_count(&self) -> u32 {
        self.hid_count
    }

    /// 最近一次收到的 HID 报告。
    pub const fn last_hid(&self) -> Option<BareHidReport> {
        self.last_hid
    }

    /// 已触发复位次数。
    pub const fn reset_count(&self) -> u32 {
        self.resets
    }

    fn push_uart(&mut self, bytes: &[u8]) {
        let avail = self.uart_out.len().saturating_sub(self.uart_len);
        let n = bytes.len().min(avail);
        self.uart_out[self.uart_len..self.uart_len + n].copy_from_slice(&bytes[..n]);
        self.uart_len += n;
    }

    fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name_buf[..self.name_len]).unwrap_or("virtual-bare")
    }
}

impl BareHal for VirtualBareHal {
    fn device_info(&self) -> BareDeviceInfo<'_> {
        BareDeviceInfo {
            name: self.name_str(),
            arch: "bare-virtual-no_std",
            firmware: env!("CARGO_PKG_VERSION"),
            caps: BareCaps::EMPTY
                .with(BareCaps::SERIAL)
                .with(BareCaps::GPIO)
                .with(BareCaps::HID)
                .with(BareCaps::MEM_READ)
                .with(BareCaps::MEM_WRITE)
                .with(BareCaps::FRAMEBUFFER)
                .with(BareCaps::MONITOR)
                .with(BareCaps::POWER),
            fb_width: 64,
            fb_height: 32,
        }
    }

    fn serial_write(&mut self, data: &[u8]) -> usize {
        self.ticks = self.ticks.wrapping_add(1);
        // 简单的裸机 UART 交互响应：遇到 `ping` 回 `PONG`，否则回显并附 `OK`。
        let trimmed = core::str::from_utf8(data).unwrap_or("").trim();
        if trimmed == "ping" {
            self.push_uart(b"PONG\r\n");
        } else if trimmed == "status" {
            self.push_uart(b"BOARD=OK OS=NONE HEAP=0\r\n");
        } else if !data.is_empty() {
            self.push_uart(b"RX:");
            self.push_uart(data);
        }
        data.len()
    }

    fn serial_read(&mut self, out: &mut [u8]) -> usize {
        let n = self.uart_len.min(out.len());
        out[..n].copy_from_slice(&self.uart_out[..n]);
        if n < self.uart_len {
            self.uart_out.copy_within(n..self.uart_len, 0);
        }
        self.uart_len -= n;
        n
    }

    fn gpio_read(&mut self, pin: u16) -> Option<bool> {
        self.gpio.get(usize::from(pin)).copied()
    }

    fn gpio_write(&mut self, pin: u16, high: bool) -> bool {
        if let Some(slot) = self.gpio.get_mut(usize::from(pin)) {
            *slot = high;
            true
        } else {
            false
        }
    }

    fn hid_inject(&mut self, report: BareHidReport) -> bool {
        self.hid_count = self.hid_count.wrapping_add(1);
        self.last_hid = Some(report);
        true
    }

    fn mem_read(&mut self, addr: u64, out: &mut [u8]) -> usize {
        let Ok(offset) = usize::try_from(addr) else {
            return 0;
        };
        if offset >= self.mem.len() {
            return 0;
        }
        let n = (self.mem.len() - offset).min(out.len());
        out[..n].copy_from_slice(&self.mem[offset..offset + n]);
        n
    }

    fn mem_write(&mut self, addr: u64, data: &[u8]) -> usize {
        let Ok(offset) = usize::try_from(addr) else {
            return 0;
        };
        if offset >= self.mem.len() {
            return 0;
        }
        let n = (self.mem.len() - offset).min(data.len());
        self.mem[offset..offset + n].copy_from_slice(&data[..n]);
        n
    }

    fn framebuffer_read(&mut self, offset: u32, out: &mut [u8]) -> usize {
        let off = offset as usize;
        if off >= self.fb.len() {
            return 0;
        }
        let n = (self.fb.len() - off).min(out.len());
        out[..n].copy_from_slice(&self.fb[off..off + n]);
        n
    }

    fn monitor_exec(&mut self, cmd: &str, out: &mut [u8]) -> usize {
        self.ticks = self.ticks.wrapping_add(1);
        let reply: &[u8] = if cmd == "help" {
            b"commands: help, info, gpio, hid, echo <text>"
        } else if cmd == "info" {
            b"rf-bare virtual board | no_std | heap=0 | gpio=16 | ram=1024B | oled=64x32"
        } else if let Some(rest) = cmd.strip_prefix("echo ") {
            rest.as_bytes()
        } else if cmd == "gpio" {
            let mut pos = 0;
            for (idx, &high) in self.gpio.iter().enumerate() {
                if pos + 2 > out.len() {
                    break;
                }
                out[pos] = if high { b'1' } else { b'0' };
                pos += 1;
                if idx + 1 < self.gpio.len() && pos < out.len() {
                    out[pos] = b',';
                    pos += 1;
                }
            }
            return pos;
        } else if cmd == "hid" {
            if self.hid_count > 0 {
                b"hid_active=true"
            } else {
                b"hid_active=false"
            }
        } else {
            b"unknown monitor command (try: help)"
        };
        let n = reply.len().min(out.len());
        out[..n].copy_from_slice(&reply[..n]);
        n
    }

    fn reset(&mut self, hard: bool) -> bool {
        self.resets = self.resets.wrapping_add(1);
        if hard {
            self.gpio = [false; 16];
            self.mem.fill(0);
        }
        self.uart_len = 0;
        self.push_uart(b"RF-BARE-RESET OK\r\n");
        true
    }
}
