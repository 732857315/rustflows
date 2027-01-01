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
pub(crate) const OP_DOWNLOAD_REQ: u8 = 3;
/// 设置后续上传的目标目录（空字符串恢复默认下载目录）。
pub const OP_SET_UPLOAD_DIR: u8 = 4;
/// 创建远端目录。
pub const OP_MKDIR_REQ: u8 = 5;
/// 删除远端文件或目录（禁止删除根目录与盘符）。
pub const OP_DELETE_REQ: u8 = 6;
/// 重命名或移动远端文件/目录。
pub const OP_RENAME_REQ: u8 = 7;
const OP_OP_RESP: u8 = 8;
const MAX_ENTRIES: usize = 200;
/// Windows 盘符根目录哨兵路径：在 `C:\` 点“上一级”时切换到该视图列举全部可用磁盘驱动器。
const WIN_DRIVES_SENTINEL: &str = "__DRIVES__";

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
    /// 设置后续上传文件的目标目录（空字符串恢复默认下载目录）。
    SetUploadDir(String),
    /// 请求创建目录。
    MkdirReq(String),
    /// 请求删除文件或目录。
    DeleteReq(String),
    /// 请求重命名或移动文件/目录。
    RenameReq { from: String, to: String },
    /// 写操作结果响应（`op` 对应 `OP_SET_UPLOAD_DIR` 等常量）。
    OpResp { ok: bool, op: u8, message: String },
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

/// 编码设置上传目标目录请求（空字符串恢复默认目录）。
pub fn encode_set_upload_dir(path: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + path.len());
    out.extend_from_slice(MAGIC);
    out.push(OP_SET_UPLOAD_DIR);
    push_str(&mut out, path);
    out
}

/// 编码新建目录请求。
pub fn encode_mkdir_req(path: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + path.len());
    out.extend_from_slice(MAGIC);
    out.push(OP_MKDIR_REQ);
    push_str(&mut out, path);
    out
}

/// 编码删除文件或目录请求。
pub fn encode_delete_req(path: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + path.len());
    out.extend_from_slice(MAGIC);
    out.push(OP_DELETE_REQ);
    push_str(&mut out, path);
    out
}

/// 编码重命名/移动请求。
pub fn encode_rename_req(from: &str, to: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + from.len() + to.len());
    out.extend_from_slice(MAGIC);
    out.push(OP_RENAME_REQ);
    push_str(&mut out, from);
    push_str(&mut out, to);
    out
}

/// 编码文件写操作结果响应。
pub fn encode_op_resp(ok: bool, op: u8, message: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + message.len());
    out.extend_from_slice(MAGIC);
    out.push(OP_OP_RESP);
    out.push(u8::from(ok));
    out.push(op);
    push_str(&mut out, message);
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
        OP_SET_UPLOAD_DIR => Some(FileBrowserMsg::SetUploadDir(
            read_str(body, &mut pos)?.to_owned(),
        )),
        OP_MKDIR_REQ => Some(FileBrowserMsg::MkdirReq(
            read_str(body, &mut pos)?.to_owned(),
        )),
        OP_DELETE_REQ => Some(FileBrowserMsg::DeleteReq(
            read_str(body, &mut pos)?.to_owned(),
        )),
        OP_RENAME_REQ => {
            let from = read_str(body, &mut pos)?.to_owned();
            let to = read_str(body, &mut pos)?.to_owned();
            Some(FileBrowserMsg::RenameReq { from, to })
        }
        OP_OP_RESP => {
            let ok = *body.get(pos)? != 0;
            pos += 1;
            let req_op = *body.get(pos)?;
            pos += 1;
            let message = read_str(body, &mut pos)?.to_owned();
            Some(FileBrowserMsg::OpResp {
                ok,
                op: req_op,
                message,
            })
        }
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

/// 返回当前用户的系统主目录：Windows 优先 `USERPROFILE`（避免 Cadence/EDA/Git 等软件改写 `HOME`），
/// Unix 优先 `HOME`。
pub(crate) fn user_home_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let raw = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(target_os = "windows"))]
    let raw = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    raw.map(PathBuf::from).filter(|p| p.is_dir())
}

/// 默认起始目录（桌面为用户主目录；Android/Quest 优先公共下载/共享存储目录，不可读时回退可写沙盒目录）。
pub fn default_browse_dir() -> PathBuf {
    default_browse_dir_with_fallback(None)
}

fn default_browse_dir_with_fallback(fallback: Option<&Path>) -> PathBuf {
    #[cfg(target_os = "android")]
    {
        for cand in [
            Path::new("/storage/emulated/0/Download/RustFlows"),
            Path::new("/storage/emulated/0/Download"),
            Path::new("/storage/emulated/0"),
        ] {
            if std::fs::read_dir(cand).is_ok() {
                return cand.to_path_buf();
            }
        }
        if let Some(dir) = fallback {
            let _ = std::fs::create_dir_all(dir);
            if std::fs::read_dir(dir).is_ok() {
                return dir.to_path_buf();
            }
        }
    }
    if let Some(home) = user_home_dir() {
        return home;
    }
    if let Some(dir) = fallback
        && std::fs::read_dir(dir).is_ok()
    {
        return dir.to_path_buf();
    }
    std::env::current_dir()
        .ok()
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// 去掉 Windows `canonicalize()` 自动添加的 `\\?\` / `\\?\UNC\` 逐字路径前缀。
///
/// 带 `\\?\` 前缀的路径会禁用 Win32 路径规范化，跨平台拼接出 `/` 时会直接被内核拒绝，
/// 且界面展示不够友好。
pub(crate) fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        path.to_owned()
    }
}

/// 判断一个远端路径是否为 Windows 风格路径（如 `C:\Users` 或含反斜杠）。
fn is_windows_remote_path(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') || path.contains('\\')
}

/// 在本机安全列举指定目录内容。
pub fn list_local_dir(requested: &str) -> RemoteDirListing {
    list_local_dir_in(requested, None)
}

/// 在本机安全列举指定目录内容，请求为空且系统主目录不可读时优先回退到 `fallback_dir`。
pub(crate) fn list_local_dir_in(requested: &str, fallback_dir: Option<&Path>) -> RemoteDirListing {
    let req = requested.trim();
    #[cfg(target_os = "windows")]
    if req == WIN_DRIVES_SENTINEL {
        let mut entries = Vec::new();
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if Path::new(&root).is_dir() {
                entries.push(RemoteFileEntry {
                    name: root,
                    is_dir: true,
                    size: 0,
                });
            }
        }
        return RemoteDirListing {
            path: WIN_DRIVES_SENTINEL.to_owned(),
            parent: String::new(),
            error: None,
            entries,
        };
    }

    let target = if req.is_empty() {
        default_browse_dir_with_fallback(fallback_dir)
    } else {
        PathBuf::from(req)
    };
    let canonical = target.canonicalize().unwrap_or(target);
    let path_str = strip_verbatim_prefix(&canonical.to_string_lossy());
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut parent_str = canonical
        .parent()
        .map(|p| strip_verbatim_prefix(&p.to_string_lossy()))
        .filter(|p| p != &path_str)
        .unwrap_or_default();
    // Windows 磁盘根目录（如 `C:\`）没有父目录时，提供切换到全部盘符视图的入口。
    #[cfg(target_os = "windows")]
    if parent_str.is_empty() && is_windows_remote_path(&path_str) {
        parent_str = WIN_DRIVES_SENTINEL.to_owned();
    }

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

/// 拼接远端子路径（自动按对端操作系统风格选择 `\` 或 `/` 分隔符，避免 macOS 控制 Windows 拼出混斜杠路径）。
pub fn join_remote_path(dir: &str, name: &str) -> String {
    let dir = strip_verbatim_prefix(dir.trim());
    let name = name.trim();
    if dir.is_empty() || dir == WIN_DRIVES_SENTINEL {
        return name.to_owned();
    }
    if is_windows_remote_path(&dir) {
        let sep = if dir.ends_with('\\') || dir.ends_with('/') {
            ""
        } else {
            "\\"
        };
        format!("{dir}{sep}{name}")
    } else {
        let sep = if dir.ends_with('/') { "" } else { "/" };
        format!("{dir}{sep}{name}")
    }
}

/// 判断路径是否为根目录、盘符根目录或空路径（禁止误删/重命名）。
fn is_protected_root(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s == WIN_DRIVES_SENTINEL || s == "/" || s == "\\" || s == "." || s == ".." {
        return true;
    }
    let b = s.as_bytes();
    if b.len() <= 3 && b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return b.len() == 2 || b[2] == b'\\' || b[2] == b'/';
    }
    std::path::Path::new(s).parent().is_none()
}

/// 在本机创建目录（含缺失父目录）。
pub fn mkdir_local(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == WIN_DRIVES_SENTINEL {
        return Err("目录路径不能为空".to_owned());
    }
    std::fs::create_dir_all(trimmed).map_err(|e| format!("创建目录失败：{e}"))?;
    Ok(format!("已创建目录：{trimmed}"))
}

/// 在本机删除文件或目录（拒绝根目录与盘符根目录）。
pub fn delete_local(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    if is_protected_root(trimmed) {
        return Err("安全保护：禁止删除空路径或根目录".to_owned());
    }
    let p = std::path::Path::new(trimmed);
    let meta = std::fs::symlink_metadata(p).map_err(|e| format!("路径不存在：{e}"))?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        std::fs::remove_dir_all(p).map_err(|e| format!("删除目录失败：{e}"))?;
    } else {
        std::fs::remove_file(p).map_err(|e| format!("删除文件失败：{e}"))?;
    }
    Ok(format!("已删除：{trimmed}"))
}

/// 在本机重命名或移动文件/目录。
pub fn rename_local(from: &str, to: &str) -> Result<String, String> {
    let f = from.trim();
    let t = to.trim();
    if is_protected_root(f) || is_protected_root(t) {
        return Err("安全保护：源路径或目标路径无效".to_owned());
    }
    std::fs::rename(f, t).map_err(|e| format!("重命名失败：{e}"))?;
    Ok(format!("已重命名为：{t}"))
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

    #[test]
    fn windows_verbatim_prefix_and_cross_os_join_remote_path() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\Users\admin"),
            r"C:\Users\admin"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\server\share"),
            r"\\server\share"
        );
        assert_eq!(
            join_remote_path(r"\\?\C:\Users\admin", "Desktop"),
            r"C:\Users\admin\Desktop"
        );
        assert_eq!(join_remote_path(r"C:\", "Windows"), r"C:\Windows");
        assert_eq!(join_remote_path(WIN_DRIVES_SENTINEL, r"D:\"), r"D:\");
        assert_eq!(join_remote_path("/Users/admin", "Desktop"), "/Users/admin/Desktop");
        assert_eq!(join_remote_path("/", "tmp"), "/tmp");
    }

    #[test]
    fn mkdir_rename_delete_and_root_protection() {
        assert!(delete_local("/").is_err());
        assert!(delete_local("").is_err());
        #[cfg(target_os = "windows")]
        assert!(delete_local(r"C:\").is_err());

        let base = std::env::temp_dir().join(format!("rf-fb-ops-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir_a = base.join("alpha");
        let dir_b = base.join("beta");
        assert!(mkdir_local(&dir_a.to_string_lossy()).is_ok());
        assert!(dir_a.is_dir());
        assert!(rename_local(&dir_a.to_string_lossy(), &dir_b.to_string_lossy()).is_ok());
        assert!(!dir_a.exists() && dir_b.is_dir());
        let file = dir_b.join("note.txt");
        std::fs::write(&file, b"ok").unwrap();
        assert!(delete_local(&file.to_string_lossy()).is_ok());
        assert!(!file.exists());
        assert!(delete_local(&base.to_string_lossy()).is_ok());
        assert!(!base.exists());

        assert_eq!(
            decode_file_browser(&encode_set_upload_dir("/tmp/in")),
            Some(FileBrowserMsg::SetUploadDir("/tmp/in".to_owned()))
        );
        assert_eq!(
            decode_file_browser(&encode_mkdir_req("/tmp/new")),
            Some(FileBrowserMsg::MkdirReq("/tmp/new".to_owned()))
        );
        assert_eq!(
            decode_file_browser(&encode_delete_req("/tmp/old")),
            Some(FileBrowserMsg::DeleteReq("/tmp/old".to_owned()))
        );
        assert_eq!(
            decode_file_browser(&encode_rename_req("/tmp/a", "/tmp/b")),
            Some(FileBrowserMsg::RenameReq {
                from: "/tmp/a".to_owned(),
                to: "/tmp/b".to_owned(),
            })
        );
        assert_eq!(
            decode_file_browser(&encode_op_resp(true, OP_MKDIR_REQ, "ok")),
            Some(FileBrowserMsg::OpResp {
                ok: true,
                op: OP_MKDIR_REQ,
                message: "ok".to_owned(),
            })
        );
    }
}
