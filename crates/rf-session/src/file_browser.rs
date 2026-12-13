//! 远端文件浏览器协议（运行在 `ChannelKind::Data` 上，魔数 `b"RFFB"`）。
//!
//! - 仅在被控端明确授予 `Capability::FileOut` 时响应目录列举与文件下载请求；
//! - 单次目录列举严格限制最多 200 条记录，目录在前、文件按名排序；
//! - 文件下载直接复用 [`crate::Outbox`]（逐块 + 整文件 SHA-256 校验，经 `ChannelKind::File` 回传，
//!   并在控制端写入受保护的下载目录，不覆盖已有文件）。

use std::path::{Path, PathBuf};

const MAGIC: &[u8; 4] = b"RFFB";
const OP_LIST_REQ: u8 = 1;
const OP_LIST_RESP: u8 = 2;
const OP_DOWNLOAD_REQ: u8 = 3;
const MAX_ENTRIES: usize = 200;

/// 远端目录中的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFileEntry {
    /// 文件或子目录名称。
    pub name: String,
    /// 是否为目录。
    pub is_dir: bool,
    /// 文件大小（字节；目录为 0）。
    pub size: u64,
}

/// 远端目录列表响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteDirListing {
    /// 当前完整路径。
    pub path: String,
    /// 上级目录路径（根目录为空）。
    pub parent: String,
    /// 若列举失败则为错误原因。
    pub error: Option<String>,
    /// 目录项（目录在前，文件在后）。
    pub entries: Vec<RemoteFileEntry>,
}

/// 远端文件浏览器消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileBrowserMsg {
    /// 请求列举目录（空字符串表示默认主目录）。
    ListReq(String),
    /// 返回目录内容。
    ListResp(RemoteDirListing),
    /// 请求下载指定完整路径的单个普通文件。
    DownloadReq(String),
}

/// 判断数据通道载荷是否属于远端文件浏览器。
pub fn is_file_browser_message(payload: &[u8]) -> bool {
    payload.starts_with(MAGIC)
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let len = b.len().min(u16::MAX as usize) as u16;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&b[..usize::from(len)]);
}

fn read_str<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    let len_bytes = buf.get(*pos..*pos + 2)?;
    *pos += 2;
    let len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
    let raw = buf.get(*pos..*pos + len)?;
    *pos += len;
    std::str::from_utf8(raw).ok()
}

/// 编码列举目录请求。
pub fn encode_list_req(path: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + path.len());
    out.extend_from_slice(MAGIC);
    out.push(OP_LIST_REQ);
    push_str(&mut out, path);
    out
}

/// 编码下载文件请求。
pub fn encode_download_req(path: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + path.len());
    out.extend_from_slice(MAGIC);
    out.push(OP_DOWNLOAD_REQ);
    push_str(&mut out, path);
    out
}

/// 编码目录列表响应。
pub fn encode_list_resp(listing: &RemoteDirListing) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(MAGIC);
    out.push(OP_LIST_RESP);
    out.push(u8::from(listing.error.is_none()));
    push_str(&mut out, &listing.path);
    push_str(&mut out, &listing.parent);
    push_str(&mut out, listing.error.as_deref().unwrap_or(""));
    let count = listing.entries.len().min(MAX_ENTRIES) as u16;
    out.extend_from_slice(&count.to_be_bytes());
    for e in listing.entries.iter().take(usize::from(count)) {
        out.push(u8::from(e.is_dir));
        out.extend_from_slice(&e.size.to_be_bytes());
        push_str(&mut out, &e.name);
    }
    out
}

/// 解码远端文件浏览器消息。
pub fn decode_file_browser(payload: &[u8]) -> Option<FileBrowserMsg> {
    let rest = payload.strip_prefix(MAGIC.as_slice())?;
    let (&op, body) = rest.split_first()?;
    let mut pos = 0;
    match op {
        OP_LIST_REQ => Some(FileBrowserMsg::ListReq(read_str(body, &mut pos)?.to_owned())),
        OP_DOWNLOAD_REQ => Some(FileBrowserMsg::DownloadReq(
            read_str(body, &mut pos)?.to_owned(),
        )),
        OP_LIST_RESP => {
            let ok = *body.get(pos)? != 0;
            pos += 1;
            let path = read_str(body, &mut pos)?.to_owned();
            let parent = read_str(body, &mut pos)?.to_owned();
            let err_str = read_str(body, &mut pos)?;
            let count_bytes = body.get(pos..pos + 2)?;
            pos += 2;
            let count = usize::from(u16::from_be_bytes([count_bytes[0], count_bytes[1]]))
                .min(MAX_ENTRIES);
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                let is_dir = *body.get(pos)? != 0;
                pos += 1;
                let sb = body.get(pos..pos + 8)?;
                pos += 8;
                let size = u64::from_be_bytes([
                    sb[0], sb[1], sb[2], sb[3], sb[4], sb[5], sb[6], sb[7],
                ]);
                let name = read_str(body, &mut pos)?.to_owned();
                entries.push(RemoteFileEntry { name, is_dir, size });
            }
            Some(FileBrowserMsg::ListResp(RemoteDirListing {
                path,
                parent,
                error: (!ok).then(|| err_str.to_owned()),
                entries,
            }))
        }
        _ => None,
    }
}

/// 默认起始目录（用户主目录，找不到时回退当前目录）。
pub fn default_browse_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// 在本机安全列举指定目录内容。
pub fn list_local_dir(requested: &str) -> RemoteDirListing {
    let target = if requested.trim().is_empty() {
        default_browse_dir()
    } else {
        PathBuf::from(requested.trim())
    };
    let canonical = target.canonicalize().unwrap_or(target);
    let path_str = canonical.to_string_lossy().into_owned();
    let parent_str = canonical
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| p != &path_str)
        .unwrap_or_default();

    let rd = match std::fs::read_dir(&canonical) {
        Ok(r) => r,
        Err(e) => {
            return RemoteDirListing {
                path: path_str,
                parent: parent_str,
                error: Some(format!("无法读取目录：{e}")),
                entries: Vec::new(),
            };
        }
    };
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = item.metadata() else {
            continue;
        };
        if !meta.is_dir() && !meta.is_file() {
            continue;
        }
        entries.push(RemoteFileEntry {
            name,
            is_dir: meta.is_dir(),
            size: if meta.is_file() { meta.len() } else { 0 },
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    entries.truncate(MAX_ENTRIES);
    RemoteDirListing {
        path: path_str,
        parent: parent_str,
        error: None,
        entries,
    }
}

/// 拼接远端子路径。
pub fn join_remote_path(dir: &str, name: &str) -> String {
    Path::new(dir).join(name).to_string_lossy().into_owned()
}

/// 人类可读的文件大小格式。
pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_browser_codec_roundtrip_and_local_listing() {
        let req = encode_list_req("/tmp");
        assert!(is_file_browser_message(&req));
        assert_eq!(
            decode_file_browser(&req),
            Some(FileBrowserMsg::ListReq("/tmp".to_owned()))
        );

        let dl = encode_download_req("/tmp/a.txt");
        assert_eq!(
            decode_file_browser(&dl),
            Some(FileBrowserMsg::DownloadReq("/tmp/a.txt".to_owned()))
        );

        let listing = RemoteDirListing {
            path: "/Users/demo".to_owned(),
            parent: "/Users".to_owned(),
            error: None,
            entries: vec![
                RemoteFileEntry {
                    name: "Desktop".to_owned(),
                    is_dir: true,
                    size: 0,
                },
                RemoteFileEntry {
                    name: "notes.txt".to_owned(),
                    is_dir: false,
                    size: 4096,
                },
            ],
        };
        let encoded = encode_list_resp(&listing);
        assert_eq!(
            decode_file_browser(&encoded),
            Some(FileBrowserMsg::ListResp(listing))
        );

        let dir = std::env::temp_dir().join(format!("rf-fb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("hello.txt"), b"12345").unwrap();
        let listed = list_local_dir(&dir.to_string_lossy());
        assert!(listed.error.is_none());
        assert_eq!(listed.entries.len(), 2);
        assert!(listed.entries[0].is_dir && listed.entries[0].name == "sub");
        assert!(!listed.entries[1].is_dir && listed.entries[1].size == 5);
        let _ = std::fs::remove_dir_all(dir);
    }
}
