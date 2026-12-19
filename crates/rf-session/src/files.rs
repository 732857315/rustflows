//! 会话中的文件传输：控制端把文件发给被控端（例如拖到远程桌面画面上）。
//!
//! - 发送方在后台线程中先计算整个文件的 SHA-256，再分块发送，每块附带自己的 SHA-256；
//!   发送队列满时等待（背压），不会占满内存；
//! - 接收方只接受单个文件名（不含目录、`..`、控制字符或 Windows 保留名），用 rf-transfer 的
//!   状态机校验每一块的位置、长度和摘要，写入同目录下的 `.part` 文件，全部到齐且整文件摘要
//!   一致后才改名为最终文件，同名时自动加序号，不覆盖已有文件；
//! - 结果通过数据通道回执给发送方。
//!
//! 消息：文件通道 `RFFO`（提议）、`RFFC`（数据块）、`RFFX`（取消）；数据通道 `RFFA`（回执）。

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rf_link::{ChannelKind, Link, LinkError};
use rf_transfer::{
    ChunkDescriptor, ChunkOutcome, ChunkStorage, FileDescriptor, FileTransfer, Sha256Digest,
    StorageFault, TransferId, TransferLimits, validate_destination,
};

/// 每块大小（文件通道单帧上限为 1 MiB）。
pub const CHUNK: u32 = 512 * 1024;
/// 单个文件的上限。
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024 * 1024;

const OFFER: &[u8; 4] = b"RFFO";
const CHUNK_MAGIC: &[u8; 4] = b"RFFC";
const CANCEL: &[u8; 4] = b"RFFX";
const ACK: &[u8; 4] = b"RFFA";

/// 是否为文件回执（数据通道）。
pub fn is_file_ack(payload: &[u8]) -> bool {
    payload.starts_with(ACK)
}

fn be_u64(b: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(..8)?.try_into().ok()?))
}

fn be_u32(b: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(..4)?.try_into().ok()?))
}

fn digest_of(b: &[u8]) -> Option<Sha256Digest> {
    Some(Sha256Digest::from_bytes(b.get(..32)?.try_into().ok()?))
}

fn ack(id: u64, result: &Result<String, String>) -> Vec<u8> {
    let mut out = ACK.to_vec();
    out.extend_from_slice(&id.to_be_bytes());
    match result {
        Ok(name) => {
            out.push(0);
            out.extend_from_slice(name.as_bytes());
        }
        Err(e) => {
            out.push(1);
            out.extend_from_slice(e.as_bytes());
        }
    }
    out
}

fn parse_ack(payload: &[u8]) -> Option<(u64, Result<String, String>)> {
    let rest = payload.strip_prefix(ACK.as_slice())?;
    let id = be_u64(rest)?;
    let (&status, text) = rest.get(8..)?.split_first()?;
    let text = String::from_utf8_lossy(text).into_owned();
    Some((id, if status == 0 { Ok(text) } else { Err(text) }))
}

/// 一个正在发送的文件。
#[derive(Debug)]
pub struct Outgoing {
    /// 编号。
    pub id: u64,
    /// 文件名。
    pub name: String,
    /// 大小（字节）。
    pub size: u64,
    sent: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    /// 发送线程的错误。
    error: Arc<Mutex<Option<String>>>,
    /// 对方的回执：保存的文件名或错误。
    pub result: Option<Result<String, String>>,
    thread: Option<JoinHandle<()>>,
}

impl Outgoing {
    /// 已发出的字节数。
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::SeqCst)
    }

    /// 发送线程出错（例如读文件失败、连接断开）。
    pub fn error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 是否已经结束（收到回执或出错）。
    pub fn finished(&self) -> bool {
        self.result.is_some() || self.error().is_some()
    }
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            crate::agent::join_bounded(t, Duration::from_millis(250));
        }
    }
}

/// 发送方：管理本会话中发出的文件。
#[derive(Debug, Default)]
pub struct Outbox {
    next: u64,
    /// 全部发送记录（最新的在后）。
    pub items: Vec<Outgoing>,
}

fn send_retry(
    link: &Link,
    kind: ChannelKind,
    payload: Vec<u8>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("已取消".to_owned());
        }
        match link.send(kind, payload.clone()) {
            Ok(()) => return Ok(()),
            Err(LinkError::Busy) => thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn hash_file(path: &Path) -> io::Result<(u64, Sha256Digest)> {
    use sha2_shim::Hasher;
    let mut f = File::open(path)?;
    let mut h = Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        size += n as u64;
    }
    Ok((size, h.finish()))
}

/// rf-transfer 的摘要类型只提供一次性计算；大文件需要流式计算。
mod sha2_shim {
    use rf_transfer::Sha256Digest;
    use sha2::{Digest, Sha256};

    pub(super) struct Hasher(Sha256);

    impl Hasher {
        pub(super) fn new() -> Self {
            Self(Sha256::new())
        }

        pub(super) fn update(&mut self, b: &[u8]) {
            self.0.update(b);
        }

        pub(super) fn finish(self) -> Sha256Digest {
            Sha256Digest::from_bytes(self.0.finalize().into())
        }
    }
}

impl Outbox {
    /// 在后台发送一个文件。
    pub fn send(&mut self, link: Arc<Link>, path: &Path) -> io::Result<()> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "文件名无效"))?
            .to_owned();
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "只能发送文件，不能发送文件夹",
            ));
        }
        if meta.len() > MAX_FILE_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "文件太大"));
        }
        self.next += 1;
        let id = self.next;
        let sent = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let (s, c, e) = (sent.clone(), cancel.clone(), error.clone());
        let path = path.to_owned();
        let file_name = name.clone();
        let thread = thread::Builder::new()
            .name("rf-file-send".to_owned())
            .spawn(move || {
                if let Err(msg) = run_send(&link, &path, id, &file_name, &s, &c) {
                    *e.lock().unwrap_or_else(PoisonError::into_inner) = Some(msg);
                }
            })?;
        self.items.push(Outgoing {
            id,
            name,
            size: meta.len(),
            sent,
            cancel,
            error,
            result: None,
            thread: Some(thread),
        });
        Ok(())
    }

    /// 处理对方的回执。返回是否属于本发送方。
    pub fn on_ack(&mut self, payload: &[u8]) -> bool {
        let Some((id, result)) = parse_ack(payload) else {
            return false;
        };
        match self.items.iter_mut().find(|o| o.id == id) {
            Some(o) => {
                o.result = Some(result);
                true
            }
            None => false,
        }
    }

    /// 正在发送（尚未结束）的文件。
    pub fn active(&self) -> impl Iterator<Item = &Outgoing> {
        self.items.iter().filter(|o| !o.finished())
    }
}

fn run_send(
    link: &Link,
    path: &Path,
    id: u64,
    name: &str,
    sent: &AtomicU64,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let (size, digest) = hash_file(path).map_err(|e| e.to_string())?;
    let mut offer = OFFER.to_vec();
    offer.extend_from_slice(&id.to_be_bytes());
    offer.extend_from_slice(&size.to_be_bytes());
    offer.extend_from_slice(&CHUNK.to_be_bytes());
    offer.extend_from_slice(digest.as_bytes());
    offer.extend_from_slice(name.as_bytes());
    send_retry(link, ChannelKind::File, offer, cancel)?;
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; CHUNK as usize];
    let mut index = 0u32;
    loop {
        let mut n = 0;
        while n < buf.len() {
            let r = f.read(&mut buf[n..]).map_err(|e| e.to_string())?;
            if r == 0 {
                break;
            }
            n += r;
        }
        if n == 0 {
            break;
        }
        let data = &buf[..n];
        let mut msg = Vec::with_capacity(48 + n);
        msg.extend_from_slice(CHUNK_MAGIC);
        msg.extend_from_slice(&id.to_be_bytes());
        msg.extend_from_slice(&index.to_be_bytes());
        msg.extend_from_slice(Sha256Digest::of(data).as_bytes());
        msg.extend_from_slice(data);
        if let Err(e) = send_retry(link, ChannelKind::File, msg, cancel) {
            let mut c = CANCEL.to_vec();
            c.extend_from_slice(&id.to_be_bytes());
            let _ = link.send(ChannelKind::File, c);
            return Err(e);
        }
        sent.fetch_add(n as u64, Ordering::SeqCst);
        index += 1;
        if n < buf.len() {
            break;
        }
    }
    Ok(())
}

/// 把数据块写入 `.part` 文件的存储。
struct DiskStore {
    file: File,
    path: PathBuf,
    chunks: BTreeMap<u32, ChunkDescriptor>,
    used: u64,
}

impl ChunkStorage for DiskStore {
    fn put_chunk(
        &mut self,
        _t: TransferId,
        d: ChunkDescriptor,
        data: &[u8],
    ) -> Result<(), StorageFault> {
        if self.chunks.contains_key(&d.index) {
            return Err(StorageFault::AlreadyExists);
        }
        if data.len() != d.length as usize {
            return Err(StorageFault::LengthMismatch);
        }
        self.file
            .seek(SeekFrom::Start(d.offset))
            .and_then(|_| self.file.write_all(data))
            .map_err(|_| StorageFault::Backend("写入失败"))?;
        self.chunks.insert(d.index, d);
        self.used += data.len() as u64;
        Ok(())
    }

    fn get_chunk(&self, _t: TransferId, index: u32) -> Option<Vec<u8>> {
        let d = self.chunks.get(&index)?;
        let mut f = File::open(&self.path).ok()?;
        f.seek(SeekFrom::Start(d.offset)).ok()?;
        let mut buf = vec![0u8; d.length as usize];
        f.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    fn descriptor(&self, _t: TransferId, index: u32) -> Option<ChunkDescriptor> {
        self.chunks.get(&index).copied()
    }

    fn remove_transfer(&mut self, _t: TransferId) -> Result<u64, StorageFault> {
        let freed = self.used;
        self.chunks.clear();
        self.used = 0;
        let _ = std::fs::remove_file(&self.path);
        Ok(freed)
    }

    fn used_bytes(&self) -> u64 {
        self.used
    }

    fn capacity(&self) -> Option<u64> {
        None
    }
}

struct Receiving {
    name: String,
    dir: PathBuf,
    transfer: FileTransfer,
    store: DiskStore,
}

/// 接收方：保存对方发来的文件。
pub struct FileReceiver {
    default_dir: PathBuf,
    dir: PathBuf,
    active: BTreeMap<u64, Receiving>,
    /// 已保存的文件（完整路径），最新的在后。
    pub saved: Vec<PathBuf>,
    /// 失败的接收：文件名与原因。
    pub failed: Vec<(String, String)>,
}

impl std::fmt::Debug for FileReceiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileReceiver")
            .field("dir", &self.dir)
            .field("active", &self.active.len())
            .field("saved", &self.saved.len())
            .finish_non_exhaustive()
    }
}

/// 把对方发来的文件名改成在所有系统上都能保存的名字：Windows 不允许的字符（`<>:"/\|?*`
/// 与控制字符）换成 `_`，去掉结尾的点和空格，避开 `CON`、`COM1` 等保留名，并限制长度。
/// 只会得到单个文件名，不会包含路径。
pub(crate) fn portable_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() || out.chars().all(|c| c == '.') {
        out = "文件".to_owned();
    }
    let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    if reserved {
        out.insert(0, '_');
    }
    // 多数文件系统限制单个文件名 255 字节；留出余量给重名序号与临时后缀。
    const MAX: usize = 200;
    if out.len() > MAX {
        let ext = out
            .rsplit_once('.')
            .map(|(_, e)| e)
            .filter(|e| !e.is_empty() && e.len() <= 16)
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        let mut cut = MAX - ext.len();
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str(&ext);
    }
    out
}

/// 同名文件存在时加序号：`a.txt` → `a (1).txt`。
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    (1..10_000)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .unwrap_or(candidate)
}

impl FileReceiver {
    /// 文件保存到 `dir`（不存在时创建）。
    pub fn new(dir: PathBuf) -> Self {
        Self {
            default_dir: dir.clone(),
            dir,
            active: BTreeMap::new(),
            saved: Vec::new(),
            failed: Vec::new(),
        }
    }

    /// 修改后续新接收文件的目标目录；传空路径时恢复默认下载目录（不影响已开始的传输）。
    pub fn set_target_dir(&mut self, path: &str) -> Result<PathBuf, String> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            self.dir = self.default_dir.clone();
            return Ok(self.dir.clone());
        }
        let target = PathBuf::from(trimmed);
        if !target.is_dir() {
            return Err(format!("目标目录不存在：{trimmed}"));
        }
        let canonical = target.canonicalize().unwrap_or(target);
        self.dir = canonical.clone();
        Ok(canonical)
    }

    /// 正在接收的文件：(文件名, 已收字节, 总字节)。
    pub fn progress(&self) -> Vec<(String, u64, u64)> {
        self.active
            .values()
            .map(|r| {
                (
                    r.name.clone(),
                    r.transfer.received_bytes(),
                    r.transfer.total_bytes(),
                )
            })
            .collect()
    }

    /// 处理文件通道上的消息。需要回执时返回回执（经数据通道发给对方）。
    pub fn on_message(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        if let Some(rest) = payload.strip_prefix(OFFER.as_slice()) {
            return self.on_offer(rest);
        }
        if let Some(rest) = payload.strip_prefix(CHUNK_MAGIC.as_slice()) {
            return self.on_chunk(rest);
        }
        if let Some(rest) = payload.strip_prefix(CANCEL.as_slice())
            && let Some(id) = be_u64(rest)
            && let Some(mut r) = self.active.remove(&id)
        {
            let _ = r.transfer.cancel(&mut r.store);
        }
        None
    }

    fn fail(&mut self, id: u64, name: &str, reason: String) -> Option<Vec<u8>> {
        if let Some(mut r) = self.active.remove(&id) {
            let _ = r.store.remove_transfer(TransferId(id));
        }
        self.failed.push((name.to_owned(), reason.clone()));
        Some(ack(id, &Err(reason)))
    }

    fn on_offer(&mut self, rest: &[u8]) -> Option<Vec<u8>> {
        let id = be_u64(rest)?;
        let size = be_u64(rest.get(8..)?)?;
        let chunk = be_u32(rest.get(16..)?)?;
        let digest = digest_of(rest.get(20..)?)?;
        let name = portable_name(&String::from_utf8_lossy(rest.get(52..)?));
        // 只接受单个文件名。
        let dest = match validate_destination(&name) {
            Ok(d) if !name.contains('/') && !name.contains('\\') => d,
            _ => return self.fail(id, &name, "文件名不允许".to_owned()),
        };
        if self.active.contains_key(&id) {
            return self.fail(id, &name, "重复的传输编号".to_owned());
        }
        let limits = TransferLimits::new(MAX_FILE_BYTES, CHUNK, 1_000_000, 64, size);
        let transfer = match FileTransfer::new(
            TransferId(id),
            FileDescriptor::new(dest, size, digest),
            chunk,
            limits,
        ) {
            Ok(t) => t,
            Err(e) => return self.fail(id, &name, e.to_string()),
        };
        let target_dir = self.dir.clone();
        if let Err(e) = std::fs::create_dir_all(&target_dir) {
            return self.fail(id, &name, e.to_string());
        }
        let part = target_dir.join(format!(".{name}.{id}.part"));
        let file = match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part)
        {
            Ok(f) => f,
            Err(e) => return self.fail(id, &name, e.to_string()),
        };
        let complete = transfer.is_complete();
        self.active.insert(
            id,
            Receiving {
                name: name.clone(),
                dir: target_dir,
                transfer,
                store: DiskStore {
                    file,
                    path: part,
                    chunks: BTreeMap::new(),
                    used: 0,
                },
            },
        );
        // 空文件：没有数据块，直接完成。
        if complete {
            return self.finish(id);
        }
        None
    }

    fn on_chunk(&mut self, rest: &[u8]) -> Option<Vec<u8>> {
        let id = be_u64(rest)?;
        let index = be_u32(rest.get(8..)?)?;
        let digest = digest_of(rest.get(12..)?)?;
        let data = rest.get(44..)?;
        let r = self.active.get_mut(&id)?;
        let offset = u64::from(index) * u64::from(r.transfer.chunk_size());
        let d = ChunkDescriptor::new(index, offset, data.len() as u32, digest);
        match r.transfer.accept_chunk(&mut r.store, d, data) {
            Ok(ChunkOutcome::Complete { .. }) => self.finish(id),
            Ok(_) => None,
            Err(e) => {
                let name = r.name.clone();
                self.fail(id, &name, e.to_string())
            }
        }
    }

    fn finish(&mut self, id: u64) -> Option<Vec<u8>> {
        let r = self.active.remove(&id)?;
        let Receiving {
            name, dir, store, ..
        } = r;
        let DiskStore { file, path, .. } = store;
        drop(file);
        let dest = unique_path(&dir, &name);
        match std::fs::rename(&path, &dest) {
            Ok(()) => {
                let saved = dest
                    .file_name()
                    .map_or_else(|| name.clone(), |n| n.to_string_lossy().into_owned());
                self.saved.push(dest);
                Some(ack(id, &Ok(saved)))
            }
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                self.failed.push((name, e.to_string()));
                Some(ack(id, &Err(e.to_string())))
            }
        }
    }
}

impl Drop for FileReceiver {
    fn drop(&mut self) {
        // 会话结束时删除未完成的部分文件。
        for (_, mut r) in std::mem::take(&mut self.active) {
            let _ = r.store.remove_transfer(TransferId(0));
        }
    }
}

/// 接收文件的默认目录：桌面为用户“下载/RustFlows”，Android 若公共下载目录可写则写入其中，否则回退到沙盒目录。
/// Windows 优先使用 `USERPROFILE`，避免外部工程软件（如 Cadence/EDA/MSYS）设置的 `HOME` 劫持下载目录。
pub fn downloads_dir(fallback: &Path) -> PathBuf {
    #[cfg(target_os = "android")]
    {
        let pub_dl = PathBuf::from("/storage/emulated/0/Download/RustFlows");
        if std::fs::create_dir_all(&pub_dl).is_ok() {
            pub_dl
        } else {
            fallback.join("received")
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        #[cfg(target_os = "windows")]
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
        #[cfg(not(target_os = "windows"))]
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        match home {
            Some(h) if cfg!(not(target_os = "ios")) => {
                PathBuf::from(h).join("Downloads").join("RustFlows")
            }
            _ => fallback.join("received"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_other_systems_are_made_portable() {
        assert_eq!(portable_name("截图 10:30.png"), "截图 10_30.png");
        assert_eq!(portable_name("a<b>c|d?e*f\"g.txt"), "a_b_c_d_e_f_g.txt");
        assert_eq!(portable_name("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(portable_name("dir\\x.txt"), "dir_x.txt");
        assert_eq!(portable_name("notes. . "), "notes");
        assert_eq!(portable_name("..."), "文件");
        assert_eq!(portable_name(""), "文件");
        assert_eq!(portable_name("CON.txt"), "_CON.txt");
        assert_eq!(portable_name("com1"), "_com1");
        assert_eq!(portable_name("COM0.txt"), "COM0.txt");
        assert_eq!(portable_name("console.txt"), "console.txt");
        assert_eq!(portable_name("tab\there"), "tab_here");
        let long = format!("{}.pdf", "文".repeat(100));
        let short = portable_name(&long);
        assert!(short.len() <= 200 && short.ends_with(".pdf"), "{short}");
        for n in ["截图 10:30.png", "CON", "a/b", "x. "] {
            assert!(validate_destination(&portable_name(n)).is_ok(), "{n}");
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 发送方的消息直接交给接收方（不经网络）。
    fn deliver(path: &Path, name: &str, rx: &mut FileReceiver) -> Option<Vec<u8>> {
        let data = std::fs::read(path).unwrap();
        let mut offer = OFFER.to_vec();
        offer.extend_from_slice(&7u64.to_be_bytes());
        offer.extend_from_slice(&(data.len() as u64).to_be_bytes());
        offer.extend_from_slice(&CHUNK.to_be_bytes());
        offer.extend_from_slice(Sha256Digest::of(&data).as_bytes());
        offer.extend_from_slice(name.as_bytes());
        let mut last = rx.on_message(&offer);
        // 倒序发送（测试乱序与重复）。
        let chunks: Vec<&[u8]> = data.chunks(CHUNK as usize).collect();
        for (i, c) in chunks
            .iter()
            .enumerate()
            .rev()
            .chain(chunks.iter().enumerate().take(1))
        {
            let mut m = CHUNK_MAGIC.to_vec();
            m.extend_from_slice(&7u64.to_be_bytes());
            m.extend_from_slice(&(i as u32).to_be_bytes());
            m.extend_from_slice(Sha256Digest::of(c).as_bytes());
            m.extend_from_slice(c);
            if let Some(a) = rx.on_message(&m) {
                last = Some(a);
            }
        }
        last
    }

    #[test]
    fn receives_verifies_and_never_overwrites() {
        let src = tmp("src");
        let dst = tmp("dst");
        let path = src.join("报告.bin");
        let data: Vec<u8> = (0..(CHUNK as usize * 2 + 123))
            .map(|i| (i * 7) as u8)
            .collect();
        std::fs::write(&path, &data).unwrap();
        std::fs::write(dst.join("报告.bin"), b"existing").unwrap();
        let mut rx = FileReceiver::new(dst.clone());
        let a = deliver(&path, "报告.bin", &mut rx).unwrap();
        assert_eq!(parse_ack(&a), Some((7, Ok("报告 (1).bin".to_owned()))));
        assert_eq!(std::fs::read(dst.join("报告 (1).bin")).unwrap(), data);
        assert_eq!(std::fs::read(dst.join("报告.bin")).unwrap(), b"existing");
        // 没有遗留的部分文件。
        assert!(
            std::fs::read_dir(&dst).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".part"))
        );
        let _ = std::fs::remove_dir_all(src);
        let _ = std::fs::remove_dir_all(dst);
    }

    #[test]
    fn rejects_paths_and_corrupt_chunks() {
        let dst = tmp("bad");
        let mut rx = FileReceiver::new(dst.clone());
        // 路径、保留名与控制字符被改写成接收目录里的单个文件名，不会写到目录之外。
        let renamed = tmp("renamed");
        let mut rx0 = FileReceiver::new(renamed.clone());
        for (i, bad) in ["../evil", "a/b.txt", "", "CON", "x\u{0}y"]
            .iter()
            .enumerate()
        {
            let mut offer = OFFER.to_vec();
            offer.extend_from_slice(&(10 + i as u64).to_be_bytes());
            offer.extend_from_slice(&3u64.to_be_bytes());
            offer.extend_from_slice(&CHUNK.to_be_bytes());
            offer.extend_from_slice(Sha256Digest::of(b"abc").as_bytes());
            offer.extend_from_slice(bad.as_bytes());
            assert!(rx0.on_message(&offer).is_none(), "{bad:?} 应改名后接收");
        }
        assert!(!renamed.parent().unwrap().join("evil").exists());
        for entry in std::fs::read_dir(&renamed).unwrap() {
            let path = entry.unwrap().path();
            assert_eq!(path.parent(), Some(renamed.as_path()));
        }
        drop(rx0);
        let _ = std::fs::remove_dir_all(renamed);
        // 数据块摘要不符：失败并删除部分文件。
        let mut offer = OFFER.to_vec();
        offer.extend_from_slice(&2u64.to_be_bytes());
        offer.extend_from_slice(&3u64.to_be_bytes());
        offer.extend_from_slice(&CHUNK.to_be_bytes());
        offer.extend_from_slice(Sha256Digest::of(b"abc").as_bytes());
        offer.extend_from_slice(b"ok.txt");
        assert!(rx.on_message(&offer).is_none());
        let mut m = CHUNK_MAGIC.to_vec();
        m.extend_from_slice(&2u64.to_be_bytes());
        m.extend_from_slice(&0u32.to_be_bytes());
        m.extend_from_slice(Sha256Digest::of(b"abc").as_bytes());
        m.extend_from_slice(b"abd");
        let a = rx.on_message(&m).unwrap();
        assert!(matches!(parse_ack(&a), Some((2, Err(_)))));
        assert!(!dst.join("ok.txt").exists());
        assert!(
            std::fs::read_dir(&dst).unwrap().next().is_none(),
            "不应留下任何文件"
        );
        let _ = std::fs::remove_dir_all(dst);
    }

    #[test]
    fn empty_file_and_unique_names() {
        let dst = tmp("empty");
        let mut rx = FileReceiver::new(dst.clone());
        let mut offer = OFFER.to_vec();
        offer.extend_from_slice(&3u64.to_be_bytes());
        offer.extend_from_slice(&0u64.to_be_bytes());
        offer.extend_from_slice(&CHUNK.to_be_bytes());
        offer.extend_from_slice(Sha256Digest::of(b"").as_bytes());
        offer.extend_from_slice(b"empty");
        let a = rx.on_message(&offer).unwrap();
        assert_eq!(parse_ack(&a), Some((3, Ok("empty".to_owned()))));
        assert_eq!(std::fs::metadata(dst.join("empty")).unwrap().len(), 0);
        assert_eq!(unique_path(&dst, "empty"), dst.join("empty (1)"));
        let _ = std::fs::remove_dir_all(dst);
    }
}
