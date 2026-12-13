//! 为 Windows `rustflows.exe` 嵌入多分辨率原生图标资源（`assets/icon.ico`）。
//!
//! 直接按标准 Win32 `.res` 二进制格式生成 `RT_ICON` 与 `RT_GROUP_ICON`，
//! 无需额外 crate 依赖，也不依赖外部 `rc.exe` 路径；MSVC `link.exe` 可直接链接 `.res`。

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_ENV");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let manifest_dir = match env::var("CARGO_MANIFEST_DIR") {
        Ok(d) => PathBuf::from(d),
        Err(_) => return,
    };
    let out_dir = match env::var("OUT_DIR") {
        Ok(d) => PathBuf::from(d),
        Err(_) => return,
    };
    let ico_path = manifest_dir.join("../../assets/icon.ico");
    let Ok(ico_bytes) = fs::read(&ico_path) else {
        println!("cargo:warning=未找到 Windows 图标文件：{}", ico_path.display());
        return;
    };
    let Some(res_bytes) = build_icon_res(&ico_bytes) else {
        println!("cargo:warning=解析 assets/icon.ico 失败，跳过 PE 图标嵌入");
        return;
    };
    let res_path = out_dir.join("rustflows-icon.res");
    if fs::write(&res_path, res_bytes).is_ok() {
        println!("cargo:rustc-link-arg-bin=rustflows={}", res_path.display());
    }
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn push_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, data: &[u8]) {
    let data_size = match u32::try_from(data.len()) {
        Ok(n) => n,
        Err(_) => return,
    };
    // 固定 32 字节标准 Win32 RESOURCEHEADER（数值型 TYPE 与 NAME 各占 4 字节：0xFFFF + id）。
    push_u32(out, data_size);
    push_u32(out, 32); // HeaderSize
    push_u16(out, 0xFFFF);
    push_u16(out, res_type);
    push_u16(out, 0xFFFF);
    push_u16(out, res_id);
    push_u32(out, 0); // DataVersion
    push_u16(out, 0x1030); // MemoryFlags (MOVEABLE | PURE | DISCARDABLE)
    push_u16(out, 0x0409); // LanguageId (en-US / neutral fallback)
    push_u32(out, 0); // Version
    push_u32(out, 0); // Characteristics
    out.extend_from_slice(data);
    pad4(out);
}

fn build_icon_res(ico: &[u8]) -> Option<Vec<u8>> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let kind = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    if reserved != 0 || kind != 1 || count == 0 {
        return None;
    }
    let dir_end = 6usize.checked_add(usize::from(count).checked_mul(16)?)?;
    if ico.len() < dir_end {
        return None;
    }

    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;

    let mut res = Vec::with_capacity(ico.len() + 512);
    // 32-bit .res 文件开头固定的 32 字节空资源头。
    push_u32(&mut res, 0);
    push_u32(&mut res, 32);
    push_u16(&mut res, 0xFFFF);
    push_u16(&mut res, 0);
    push_u16(&mut res, 0xFFFF);
    push_u16(&mut res, 0);
    push_u32(&mut res, 0);
    push_u16(&mut res, 0);
    push_u16(&mut res, 0);
    push_u32(&mut res, 0);
    push_u32(&mut res, 0);

    let mut group = Vec::with_capacity(6 + usize::from(count) * 14);
    push_u16(&mut group, 0);
    push_u16(&mut group, 1);
    push_u16(&mut group, count);

    for i in 0..count {
        let base = 6 + usize::from(i) * 16;
        let entry = &ico[base..base + 16];
        let bytes_in_res = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset.checked_add(bytes_in_res)?;
        let img = ico.get(offset..end)?;
        let icon_id = i.checked_add(1)?;

        push_res_entry(&mut res, RT_ICON, icon_id, img);
        // GRPICONDIRENTRY 前 12 字节与 ICONDIRENTRY 完全相同，末尾 2 字节为 RT_ICON 资源编号。
        group.extend_from_slice(&entry[..12]);
        push_u16(&mut group, icon_id);
    }

    push_res_entry(&mut res, RT_GROUP_ICON, 1, &group);
    Some(res)
}
