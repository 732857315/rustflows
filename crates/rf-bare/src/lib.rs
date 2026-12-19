//! 无操作系统裸机与 WebAssembly 的 `#![no_std]` 零堆分配 RustFlows 核心协议库。
//!
//! 设计目标：
//! - **零操作系统依赖**：`#![no_std]`、零 `alloc`、零系统时钟、零文件系统、零 `unsafe`；
//!   可直接编译到 ARM Cortex-M（`thumbv7em-none-eabihf`）、RISC-V（`riscv32imc-unknown-none-elf`）
//!   以及 WebAssembly（`wasm32-unknown-unknown`）；
//! - **任意无边界字节传输**：COBS + CRC32C 自同步成帧（UART 串口、SPI、USB-CDC、BLE、TCP、Pipe）；
//! - **零信任双向认证加密**：X25519 1-RTT 四重 DH + SHA-256 32 字节设备指纹固定 + 6 位 SAS 短码
//!   + ChaCha20-Poly1305 原地 AEAD + 严格单调序号防重放；
//! - **纯硬件无代码支持**：内置 CH9329 USB-HID 串口键鼠编码器与 `VirtualBareHal` 仿真开发板。

#![no_std]

#[cfg(any(feature = "std", test))]
extern crate std;

pub mod ch9329;
pub mod client;
pub mod cobs;
pub mod crypto;
pub mod node;
pub mod protocol;

pub use client::{ByteRing, RingTransport};
#[cfg(feature = "std")]
pub use client::{BareDeviceSummary, BareHostClient, HostError};
pub use cobs::{CobsDecoder, FrameError, crc32c, decode_frame, encode_frame, max_encoded_len};
pub use crypto::{
    BareCipher, BareFingerprint, BareKeypair, CRYPTO_OVERHEAD, CryptoError, HANDSHAKE_INIT_LEN,
    HANDSHAKE_RESP_LEN, PendingHandshake, Role, client_finish, client_initiate, node_respond,
};
pub use node::{BareHal, BareNode, BareTransport, NodeEvent, VirtualBareHal};
pub use protocol::{
    BARE_PROTOCOL_VERSION, BareCaps, BareDeviceInfo, BareHidReport, DecodedDeviceInfo,
    decode_device_info, encode_device_info,
};

#[cfg(all(test, feature = "std"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::{self, Read, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;

    /// 宿主机侧与裸机 `BareNode` 实时联动的内存双工通道（验证 100% 端到端协议栈）。
    struct InProcessBareStream {
        c2n: ByteRing<4096>,
        n2c: ByteRing<4096>,
        node: BareNode<1024>,
        hal: VirtualBareHal,
        ent_counter: u8,
    }

    impl InProcessBareStream {
        fn new(node: BareNode<1024>, hal: VirtualBareHal) -> Self {
            Self {
                c2n: ByteRing::new(),
                n2c: ByteRing::new(),
                node,
                hal,
                ent_counter: 1,
            }
        }

        fn pump(&mut self) {
            for _ in 0..8 {
                let c = self.ent_counter;
                self.ent_counter = self.ent_counter.wrapping_add(1);
                let mut tr = RingTransport {
                    rx: &mut self.c2n,
                    tx: &mut self.n2c,
                };
                let ev = self.node.poll(&mut tr, &mut self.hal, |ent| {
                    ent.fill(c ^ 0xA5);
                });
                if matches!(ev, NodeEvent::Idle) && self.c2n.is_empty() {
                    break;
                }
            }
        }
    }

    struct SharedPipe(Arc<Mutex<InProcessBareStream>>);

    impl Read for SharedPipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut g = self.0.lock().unwrap();
            g.pump();
            let n = g.n2c.pop_slice(buf);
            if n == 0 {
                Err(io::Error::new(io::ErrorKind::WouldBlock, "empty"))
            } else {
                Ok(n)
            }
        }
    }

    impl Write for SharedPipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut g = self.0.lock().unwrap();
            let n = g.c2n.push_slice(buf);
            g.pump();
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            let mut g = self.0.lock().unwrap();
            g.pump();
            Ok(())
        }
    }

    #[test]
    fn full_host_to_bare_metal_session_end_to_end() {
        let node_id = BareKeypair::from_secret_bytes([0x42; 32]);
        let client_id = BareKeypair::from_secret_bytes([0x24; 32]);
        let expected_node_fp = node_id.fingerprint();

        let all_caps = BareCaps(u64::MAX);
        let node: BareNode<1024> =
            BareNode::new(node_id, Some(client_id.fingerprint()), all_caps);
        let hal = VirtualBareHal::new("stm32-lab-01");
        let shared = Arc::new(Mutex::new(InProcessBareStream::new(node, hal)));

        let mut client = BareHostClient::new(SharedPipe(shared.clone()));
        let timeout = Duration::from_secs(2);

        let summary = client
            .connect(&client_id, Some(expected_node_fp), timeout)
            .unwrap();
        assert_eq!(summary.name, "stm32-lab-01");
        assert_eq!(summary.fingerprint, expected_node_fp);
        assert_eq!(summary.fb_width, 64);
        assert_eq!(summary.fb_height, 32);
        assert_eq!(client.sas_code(), shared.lock().unwrap().node.sas_code());

        // 1. Ping
        assert_eq!(client.ping(b"rf-bare", timeout).unwrap(), b"rf-bare");

        // 2. UART serial exchange + expect
        let boot = client.serial_expect(b"status\n", "OS=NONE", timeout).unwrap();
        assert!(boot.contains("RF-BARE-BOOT"));
        assert!(boot.contains("BOARD=OK OS=NONE HEAP=0"));

        // 3. GPIO read / write
        assert!(!client.gpio_read(4, timeout).unwrap());
        assert!(client.gpio_write(4, true, timeout).unwrap());
        assert!(client.gpio_read(4, timeout).unwrap());

        // 4. Raw USB-HID injection (BIOS/no-OS control)
        client
            .hid_inject(
                BareHidReport::Keyboard {
                    modifiers: 0x02,
                    keys: [0x04, 0, 0, 0, 0, 0],
                },
                timeout,
            )
            .unwrap();
        assert_eq!(shared.lock().unwrap().hal.hid_count(), 1);

        // 5. Memory / MMIO write & readback
        let wrote = client.mem_write(0x20, b"REG_OK!", timeout).unwrap();
        assert_eq!(wrote, 7);
        assert_eq!(client.mem_read(0x20, 7, timeout).unwrap(), b"REG_OK!");

        // 6. Monochrome OLED framebuffer readback
        let fb = client.framebuffer_read(0, 16, timeout).unwrap();
        assert_eq!(fb.len(), 16);
        assert_eq!(&fb[..8], &[0xFF; 8]);
        assert_eq!(&fb[8..16], &[0xAA; 8]);

        // 7. Firmware monitor shell (no POSIX OS!)
        let mon = client.monitor_exec("echo hello-bare", timeout).unwrap();
        assert_eq!(mon, "hello-bare");
        let gpio_csv = client.monitor_exec("gpio", timeout).unwrap();
        assert!(gpio_csv.starts_with("0,0,0,0,1,"));

        // 8. Hardware reset
        client.reset(true, timeout).unwrap();
        assert_eq!(shared.lock().unwrap().hal.reset_count(), 1);
        assert!(!client.gpio_read(4, timeout).unwrap());
    }
}
