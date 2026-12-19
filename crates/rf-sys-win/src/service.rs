//! Windows SYSTEM 系统服务管理、会话 worker 监管、SAS 代理管道与输入桌面同步。
//!
//! - 以 `LocalSystem` 运行在 Session 0，通过 `WTSGetActiveConsoleSessionId` 监控当前活动控制台会话；
//! - 在活动控制台会话中以 `CreateProcessAsUserW` 启动 `winsta0\default` 下的无窗口 worker（不启用
//!   `--unattended`，仅自动接受同账号设备与本地白名单）；
//! - 通过受 SDDL 保护的命名管道 `\\.\pipe\RustFlowsSasBroker` 提供限频、常时间令牌校验的
//!   `sas.dll!SendSAS(0)` 代理，供锁屏/UAC 场景触发 `Ctrl+Alt+Del`；
//! - 提供 `sync_thread_to_input_desktop` 供采集与注入线程在 `Default` / `Winlogon` 切换时同步桌面。

use std::ffi::{OsStr, c_void};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::panic::catch_unwind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CALL_NOT_IMPLEMENTED, ERROR_PIPE_CONNECTED, ERROR_SERVICE_ALREADY_RUNNING,
    ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE, GENERIC_READ, GENERIC_WRITE,
    GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree, NO_ERROR, STILL_ACTIVE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID,
    TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    TokenPrimary, TokenSessionId,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, READ_CONTROL,
    ReadFile, WriteFile,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_MESSAGE,
    PIPE_TYPE_MESSAGE, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx,
    RegisterServiceCtrlHandlerExW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_CONNECT,
    SC_MANAGER_CREATE_SERVICE, SC_STATUS_PROCESS_INFO, SERVICE_ACCEPT_SESSIONCHANGE,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
    SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
    SERVICE_STATUS_HANDLE, SERVICE_STATUS_PROCESS, SERVICE_STOP, SERVICE_STOP_PENDING,
    SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
    StartServiceCtrlDispatcherW, StartServiceW,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CREATEMENU, DESKTOP_CREATEWINDOW, DESKTOP_HOOKCONTROL,
    DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP, DESKTOP_WRITEOBJECTS, GetThreadDesktop,
    GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows_sys::Win32::System::SystemServices::MAXIMUM_ALLOWED;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, GetCurrentThreadId,
    GetExitCodeProcess, OpenProcessToken, PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

/// Windows 服务注册名。
pub const SERVICE_NAME: &str = "RustFlowsService";

/// Windows 服务显示名称。
pub const SERVICE_DISPLAY_NAME: &str = "RustFlows Remote Access Service";

pub(crate) const DEFAULT_DATA_DIR: &str = r"C:\ProgramData\RustFlows";

const SERVICE_DESCRIPTION: &str = "RustFlows 无人值守系统服务（支持锁屏、UAC 安全桌面与 Ctrl+Alt+Del）";
const SAS_POLICY_KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const SAS_POLICY_VALUE: &str = "SoftwareSASGeneration";
const SAS_TOKEN_FILE: &str = "sas-broker.token";
const SAS_TOKEN_BYTES: usize = 32;
const SAS_TOKEN_HEX_LEN: usize = SAS_TOKEN_BYTES * 2;
const SAS_PIPE_NAME: &str = r"\\.\pipe\RustFlowsSasBroker";
const SAS_PIPE_SDDL: &str = "D:(A;;GRGW;;;SY)(A;;GRGW;;;BA)(A;;GRGW;;;IU)";
const SAS_PIPE_BUF_SIZE: u32 = 256;
const SAS_PIPE_MAX_INSTANCES: u32 = 4;
const SAS_RATE_LIMIT: Duration = Duration::from_secs(1);
const SAS_WAIT_PIPE_MS: u32 = 1_500;
const AGENT_PORT: u16 = 47802;
const INVALID_SESSION_ID: u32 = 0xFFFF_FFFF;
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(100);
const SUPERVISOR_POLL_INTERVAL: Duration = Duration::from_millis(500);
const SPAWN_RETRY_BACKOFF: Duration = Duration::from_secs(2);
const CHILD_TERMINATE_WAIT_MS: u32 = 2_000;
const BROKER_JOIN_TIMEOUT: Duration = Duration::from_secs(1);
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
const DESKTOP_SYNC_ACCESS: u32 = DESKTOP_READOBJECTS
    | DESKTOP_WRITEOBJECTS
    | DESKTOP_HOOKCONTROL
    | DESKTOP_SWITCHDESKTOP
    | DESKTOP_CREATEMENU
    | DESKTOP_CREATEWINDOW
    | READ_CONTROL;

/// Windows 系统服务安装与运行状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WinServiceStatus {
    /// 服务是否已注册到 SCM。
    pub installed: bool,
    /// 服务当前是否处于 `SERVICE_RUNNING` 状态。
    pub running: bool,
    /// 当前调用进程是否具备管理员（提权）令牌。
    pub elevated: bool,
}

struct HandleGuard(HANDLE);

impl HandleGuard {
    fn new(handle: HANDLE) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` 为由 `HandleGuard::new` 校验的非空有效内核句柄，仅在此关闭一次。
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct ScHandleGuard(SC_HANDLE);

impl ScHandleGuard {
    fn new(handle: SC_HANDLE) -> Option<Self> {
        if handle.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn as_raw(&self) -> SC_HANDLE {
        self.0
    }
}

impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` 为由 SCM 返回的有效服务句柄，仅在此关闭一次。
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

struct LocalMemGuard(HLOCAL);

impl LocalMemGuard {
    fn new(ptr: HLOCAL) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }

    fn as_sd(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }
}

impl Drop for LocalMemGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` 为由 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 通过 LocalAlloc 分配的缓冲区，仅释放一次。
        let _ = unsafe { LocalFree(self.0) };
    }
}

struct DesktopGuard(HDESK);

impl DesktopGuard {
    fn new(handle: HDESK) -> Option<Self> {
        if handle.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn as_raw(&self) -> HDESK {
        self.0
    }
}

impl Drop for DesktopGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` 为由 `OpenInputDesktop` 打开的桌面句柄，仅在此关闭一次。
        let _ = unsafe { CloseDesktop(self.0) };
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn os_to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

fn last_error() -> u32 {
    // SAFETY: 读取当前线程最近一次 Win32 错误码，无内存访问。
    unsafe { GetLastError() }
}

fn quote_win_arg(value: &str, label: &str) -> Result<String, String> {
    if value.contains('"') || value.contains('\0') {
        return Err(format!("{label}包含非法字符（引号或 NUL）"));
    }
    let trimmed = value.trim_end_matches('\\');
    if trimmed.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    if trimmed.ends_with(':') {
        Ok(format!("\"{trimmed}\\\\\""))
    } else {
        Ok(format!("\"{trimmed}\""))
    }
}

fn path_to_quoted(path: &Path, label: &str) -> Result<String, String> {
    let text = path
        .to_str()
        .ok_or_else(|| format!("{label}包含无法表示为 UTF-8 的字符"))?;
    quote_win_arg(text, label)
}

fn build_service_bin_path(exe: &Path, data_dir: &Path) -> Result<String, String> {
    let exe_q = path_to_quoted(exe, "可执行文件路径")?;
    let dir_q = path_to_quoted(data_dir, "数据目录路径")?;
    Ok(format!("{exe_q} service run --data-dir {dir_q}"))
}

fn build_worker_cmd_line(exe: &Path, data_dir: &Path) -> Result<String, String> {
    let exe_q = path_to_quoted(exe, "可执行文件路径")?;
    let dir_q = path_to_quoted(data_dir, "数据目录路径")?;
    Ok(format!(
        "{exe_q} agent --enable-view --port {AGENT_PORT} --data-dir {dir_q}"
    ))
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

fn is_valid_token(token: &str) -> bool {
    token.len() == SAS_TOKEN_HEX_LEN && token.bytes().all(|b| b.is_ascii_hexdigit())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn fill_random_bytes(buf: &mut [u8]) -> Result<(), String> {
    let len = u32::try_from(buf.len()).map_err(|_| "随机缓冲区过长".to_owned())?;
    if let Ok(advapi) = crate::LoadedModule::load("advapi32.dll") {
        type RtlGenRandomFn = unsafe extern "system" fn(*mut c_void, u32) -> u8;
        // SAFETY: `SystemFunction036`（RtlGenRandom）导出签名为 `BOOLEAN WINAPI (PVOID, ULONG)`，与 `FARPROC` 等宽。
        if let Ok(gen_fn) = unsafe { advapi.get_symbol::<RtlGenRandomFn>(c"SystemFunction036") } {
            // SAFETY: `advapi` 仍处于加载状态，`buf` 可写 `len` 字节。
            let ok = unsafe { gen_fn(buf.as_mut_ptr().cast(), len) };
            if ok != 0 {
                return Ok(());
            }
        }
    }
    if let Ok(bcrypt) = crate::LoadedModule::load("bcrypt.dll") {
        type BCryptGenRandomFn = unsafe extern "system" fn(*mut c_void, *mut u8, u32, u32) -> i32;
        // SAFETY: `BCryptGenRandom` 导出签名为 `NTSTATUS WINAPI (BCRYPT_ALG_HANDLE, PUCHAR, ULONG, ULONG)`。
        if let Ok(gen_fn) = unsafe { bcrypt.get_symbol::<BCryptGenRandomFn>(c"BCryptGenRandom") } {
            // SAFETY: `bcrypt` 仍处于加载状态；使用 `BCRYPT_USE_SYSTEM_PREFERRED_RNG` 时算法句柄可为空，`buf` 可写 `len` 字节。
            let status = unsafe {
                gen_fn(
                    ptr::null_mut(),
                    buf.as_mut_ptr(),
                    len,
                    BCRYPT_USE_SYSTEM_PREFERRED_RNG,
                )
            };
            if status >= 0 {
                return Ok(());
            }
        }
    }
    Err("无法从系统安全随机数接口生成令牌".to_owned())
}

fn ensure_sas_token(data_dir: &Path) -> Result<(), String> {
    let path = data_dir.join(SAS_TOKEN_FILE);
    if let Ok(existing) = fs::read_to_string(&path)
        && is_valid_token(existing.trim())
    {
        return Ok(());
    }
    let mut raw = [0u8; SAS_TOKEN_BYTES];
    fill_random_bytes(&mut raw)?;
    let hex = encode_hex(&raw);
    fs::write(&path, format!("{hex}\n")).map_err(|e| format!("无法写入 SAS 令牌文件：{e}"))
}

fn read_sas_token(data_dir: &Path) -> Result<String, String> {
    let path = data_dir.join(SAS_TOKEN_FILE);
    let content = fs::read_to_string(&path).map_err(|e| format!("无法读取 SAS 令牌文件：{e}"))?;
    let token = content.trim();
    if is_valid_token(token) {
        Ok(token.to_owned())
    } else {
        Err("SAS 令牌文件格式无效".to_owned())
    }
}

/// 返回当前进程是否以管理员（提权）身份运行。
pub fn is_elevated() -> bool {
    // SAFETY: `GetCurrentProcess` 返回当前进程伪句柄，无需关闭。
    let process = unsafe { GetCurrentProcess() };
    let mut raw_token: HANDLE = ptr::null_mut();
    // SAFETY: `process` 为当前进程伪句柄，`raw_token` 为有效输出指针。
    let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw_token) };
    if opened == 0 {
        return false;
    }
    let Some(token) = HandleGuard::new(raw_token) else {
        return false;
    };
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned: u32 = 0;
    let size = std::mem::size_of::<TOKEN_ELEVATION>() as u32;
    // SAFETY: `token` 为以 `TOKEN_QUERY` 打开的有效令牌句柄，`elevation` 大小与 `TokenElevation` 匹配。
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenElevation,
            (&raw mut elevation).cast(),
            size,
            &mut returned,
        )
    };
    ok != 0 && elevation.TokenIsElevated != 0
}

fn query_service_state(service: SC_HANDLE) -> Option<SERVICE_STATUS_CURRENT_STATE> {
    let mut ssp = SERVICE_STATUS_PROCESS::default();
    let mut needed: u32 = 0;
    let size = std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32;
    // SAFETY: `service` 为具备 `SERVICE_QUERY_STATUS` 权限的有效句柄，`ssp` 与 `SC_STATUS_PROCESS_INFO` 匹配。
    let ok = unsafe {
        QueryServiceStatusEx(
            service,
            SC_STATUS_PROCESS_INFO,
            (&raw mut ssp).cast::<u8>(),
            size,
            &mut needed,
        )
    };
    if ok != 0 {
        Some(ssp.dwCurrentState)
    } else {
        None
    }
}

/// 查询 `RustFlowsService` 的安装、运行及当前进程提权状态。
pub fn status() -> WinServiceStatus {
    let elevated = is_elevated();
    // SAFETY: 连接本机 SCM，空指针表示本机与默认活动数据库。
    let raw_scm = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) };
    let Some(scm) = ScHandleGuard::new(raw_scm) else {
        return WinServiceStatus {
            installed: false,
            running: false,
            elevated,
        };
    };
    let name_w = to_wide_null(SERVICE_NAME);
    // SAFETY: `scm` 有效，`name_w` 为以 NUL 结尾的有效 UTF-16 服务名。
    let raw_svc = unsafe { OpenServiceW(scm.as_raw(), name_w.as_ptr(), SERVICE_QUERY_STATUS) };
    let Some(svc) = ScHandleGuard::new(raw_svc) else {
        return WinServiceStatus {
            installed: false,
            running: false,
            elevated,
        };
    };
    let running = query_service_state(svc.as_raw()) == Some(SERVICE_RUNNING);
    WinServiceStatus {
        installed: true,
        running,
        elevated,
    }
}

fn enable_software_sas_policy() -> Result<(), String> {
    let status = Command::new("reg.exe")
        .args([
            "add",
            SAS_POLICY_KEY,
            "/v",
            SAS_POLICY_VALUE,
            "/t",
            "REG_DWORD",
            "/d",
            "1",
            "/f",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("无法执行 reg.exe 配置 SoftwareSASGeneration：{e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "配置 SoftwareSASGeneration 策略失败：reg.exe 退出状态 {status}"
        ))
    }
}

/// 安装（或更新）并启动 `RustFlowsService` 系统服务（需管理员权限）。
pub fn install(data_dir: Option<&Path>) -> Result<(), String> {
    if !is_elevated() {
        return Err("安装系统服务需要管理员权限".to_owned());
    }
    let dir = data_dir.map_or_else(|| PathBuf::from(DEFAULT_DATA_DIR), Path::to_path_buf);
    fs::create_dir_all(&dir).map_err(|e| format!("无法创建服务数据目录：{e}"))?;
    ensure_sas_token(&dir)?;

    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let bin_path = build_service_bin_path(&exe, &dir)?;

    let name_w = to_wide_null(SERVICE_NAME);
    let display_w = to_wide_null(SERVICE_DISPLAY_NAME);
    let bin_path_w = to_wide_null(&bin_path);

    // SAFETY: 打开本机默认 SCM 数据库，空指针符合 Win32 文档约定。
    let raw_scm = unsafe {
        OpenSCManagerW(
            ptr::null(),
            ptr::null(),
            SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
        )
    };
    let Some(scm) = ScHandleGuard::new(raw_scm) else {
        return Err(format!("无法打开服务控制管理器：{}", last_error()));
    };

    // SAFETY: `scm` 有效，`name_w` 为以 NUL 结尾的 UTF-16 服务名。
    let existing = unsafe { OpenServiceW(scm.as_raw(), name_w.as_ptr(), SERVICE_ALL_ACCESS) };
    let svc = if let Some(svc) = ScHandleGuard::new(existing) {
        // SAFETY: `svc` 有效，`bin_path_w` 与 `display_w` 均以 NUL 结尾且在调用期间存活；其余可选指针为空表示保持默认。
        let updated = unsafe {
            ChangeServiceConfigW(
                svc.as_raw(),
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                bin_path_w.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                display_w.as_ptr(),
            )
        };
        if updated == 0 {
            return Err(format!("更新系统服务配置失败：{}", last_error()));
        }
        svc
    } else {
        // SAFETY: `scm` 有效，各 UTF-16 字符串以 NUL 结尾且在调用期间存活；账户与密码为空表示 LocalSystem。
        let created = unsafe {
            CreateServiceW(
                scm.as_raw(),
                name_w.as_ptr(),
                display_w.as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                bin_path_w.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
            )
        };
        let Some(svc) = ScHandleGuard::new(created) else {
            return Err(format!("创建系统服务失败：{}", last_error()));
        };
        svc
    };

    let mut desc_w = to_wide_null(SERVICE_DESCRIPTION);
    let desc = SERVICE_DESCRIPTIONW {
        lpDescription: desc_w.as_mut_ptr(),
    };
    // SAFETY: `svc` 有效，`desc` 与 `desc_w` 在调用期间保持存活。
    let desc_ok = unsafe {
        ChangeServiceConfig2W(
            svc.as_raw(),
            SERVICE_CONFIG_DESCRIPTION,
            (&raw const desc).cast(),
        )
    };
    if desc_ok == 0 {
        return Err(format!("设置系统服务描述失败：{}", last_error()));
    }

    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 3_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 10_000,
        },
    ];
    let failure = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 3_600,
        lpRebootMsg: ptr::null_mut(),
        lpCommand: ptr::null_mut(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `svc` 有效，`failure` 引用存活的 `actions` 数组且 `cActions` 与长度一致。
    let fail_ok = unsafe {
        ChangeServiceConfig2W(
            svc.as_raw(),
            SERVICE_CONFIG_FAILURE_ACTIONS,
            (&raw const failure).cast(),
        )
    };
    if fail_ok == 0 {
        return Err(format!("设置系统服务故障恢复策略失败：{}", last_error()));
    }

    enable_software_sas_policy()?;

    // SAFETY: `svc` 有效，不传递额外启动参数。
    let started = unsafe { StartServiceW(svc.as_raw(), 0, ptr::null()) };
    if started == 0 {
        let code = last_error();
        if code != ERROR_SERVICE_ALREADY_RUNNING {
            return Err(format!("启动系统服务失败：{code}"));
        }
    }
    Ok(())
}

/// 停止并卸载 `RustFlowsService` 系统服务（需管理员权限）。
pub fn uninstall() -> Result<(), String> {
    if !is_elevated() {
        return Err("卸载系统服务需要管理员权限".to_owned());
    }
    // SAFETY: 打开本机默认 SCM 数据库。
    let raw_scm = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) };
    let Some(scm) = ScHandleGuard::new(raw_scm) else {
        return Err(format!("无法打开服务控制管理器：{}", last_error()));
    };
    let name_w = to_wide_null(SERVICE_NAME);
    // SAFETY: `scm` 有效，`name_w` 为以 NUL 结尾的 UTF-16 服务名。
    let raw_svc = unsafe {
        OpenServiceW(
            scm.as_raw(),
            name_w.as_ptr(),
            SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE,
        )
    };
    let Some(svc) = ScHandleGuard::new(raw_svc) else {
        let code = last_error();
        if code == ERROR_SERVICE_DOES_NOT_EXIST {
            return Ok(());
        }
        return Err(format!("无法打开系统服务：{code}"));
    };

    let mut svc_status = SERVICE_STATUS::default();
    // SAFETY: `svc` 有效，`svc_status` 为有效输出结构体。
    let stopped = unsafe { ControlService(svc.as_raw(), SERVICE_CONTROL_STOP, &mut svc_status) };
    let already_stopped = if stopped == 0 {
        last_error() == ERROR_SERVICE_NOT_ACTIVE
    } else {
        svc_status.dwCurrentState == SERVICE_STOPPED
    };
    if !already_stopped {
        let deadline = Instant::now() + STOP_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if query_service_state(svc.as_raw()) == Some(SERVICE_STOPPED) {
                break;
            }
            thread::sleep(STOP_POLL_INTERVAL);
        }
    }

    // SAFETY: `svc` 具备 `DELETE` 权限且有效。
    let deleted = unsafe { DeleteService(svc.as_raw()) };
    if deleted == 0 {
        return Err(format!("删除系统服务失败：{}", last_error()));
    }
    Ok(())
}

/// 通过 UAC（`ShellExecuteW("runas", ...)`）以管理员身份执行当前可执行文件的服务子命令。
pub fn launch_elevated_service_cmd(args: &str) -> Result<(), String> {
    if args.contains('\0') {
        return Err("服务命令参数包含非法 NUL 字符".to_owned());
    }
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let exe_w = os_to_wide_null(exe.as_os_str());
    let verb_w = to_wide_null("runas");
    let args_w = to_wide_null(args);
    // SAFETY: `verb_w`、`exe_w`、`args_w` 均为以 NUL 结尾的有效 UTF-16 缓冲区，在调用期间保持存活。
    let ret = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb_w.as_ptr(),
            exe_w.as_ptr(),
            args_w.as_ptr(),
            ptr::null(),
            SW_HIDE,
        )
    };
    if (ret as isize) > 32 {
        Ok(())
    } else {
        Err("已取消管理员授权或无法以管理员身份执行服务命令".to_owned())
    }
}

struct SignalState {
    stop: bool,
    seq: u64,
}

struct ControlSignal {
    stop_flag: AtomicBool,
    state: Mutex<SignalState>,
    wake: Condvar,
}

impl ControlSignal {
    const fn new() -> Self {
        Self {
            stop_flag: AtomicBool::new(false),
            state: Mutex::new(SignalState {
                stop: false,
                seq: 0,
            }),
            wake: Condvar::new(),
        }
    }

    fn reset(&self) {
        self.stop_flag.store(false, Ordering::SeqCst);
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.stop = false;
        guard.seq = 0;
    }

    fn is_stopping(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire)
    }

    fn request_stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.stop = true;
        guard.seq = guard.seq.wrapping_add(1);
        self.wake.notify_all();
    }

    fn notify_session_change(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.seq = guard.seq.wrapping_add(1);
        self.wake.notify_all();
    }

    fn wait_or_stop(&self, last_seq: &mut u64, timeout: Duration) -> bool {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.stop {
            return true;
        }
        if guard.seq != *last_seq {
            *last_seq = guard.seq;
            return false;
        }
        let (guard, _) = self
            .wake
            .wait_timeout(guard, timeout)
            .unwrap_or_else(PoisonError::into_inner);
        *last_seq = guard.seq;
        guard.stop
    }
}

struct StatusTracker {
    state: SERVICE_STATUS_CURRENT_STATE,
    checkpoint: u32,
}

static SERVICE_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
static STATUS_TRACKER: Mutex<StatusTracker> = Mutex::new(StatusTracker {
    state: SERVICE_STOPPED,
    checkpoint: 0,
});
static SIGNAL: ControlSignal = ControlSignal::new();

fn report_service_status(
    state: SERVICE_STATUS_CURRENT_STATE,
    controls_accepted: u32,
    wait_hint: u32,
) {
    let mut tracker = STATUS_TRACKER
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if state == SERVICE_RUNNING
        && (tracker.state == SERVICE_STOP_PENDING || SIGNAL.is_stopping())
    {
        return;
    }
    let raw_handle = STATUS_HANDLE.load(Ordering::Acquire);
    if raw_handle == 0 {
        return;
    }
    let checkpoint = if state == SERVICE_RUNNING || state == SERVICE_STOPPED {
        tracker.checkpoint = 0;
        0
    } else {
        tracker.checkpoint = tracker.checkpoint.wrapping_add(1).max(1);
        tracker.checkpoint
    };
    tracker.state = state;
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: controls_accepted,
        dwWin32ExitCode: NO_ERROR,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: checkpoint,
        dwWaitHint: wait_hint,
    };
    let handle = raw_handle as SERVICE_STATUS_HANDLE;
    // SAFETY: `handle` 由 `RegisterServiceCtrlHandlerExW` 返回，`status` 为有效服务状态结构体，且在互斥锁下串行上报。
    let _ = unsafe { SetServiceStatus(handle, &raw const status) };
}

unsafe extern "system" fn service_ctrl_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    catch_unwind(|| match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report_service_status(SERVICE_STOP_PENDING, 0, 5_000);
            SIGNAL.request_stop();
            NO_ERROR
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            SIGNAL.notify_session_change();
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    })
    .unwrap_or(NO_ERROR)
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let _ = catch_unwind(run_service_body);
}

fn run_service_body() {
    SIGNAL.reset();
    {
        let mut tracker = STATUS_TRACKER
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        tracker.state = SERVICE_START_PENDING;
        tracker.checkpoint = 0;
    }

    let name_w = to_wide_null(SERVICE_NAME);
    // SAFETY: `name_w` 为以 NUL 结尾的 UTF-16 服务名，`service_ctrl_handler` 签名与 `LPHANDLER_FUNCTION_EX` 一致。
    let handle = unsafe {
        RegisterServiceCtrlHandlerExW(name_w.as_ptr(), Some(service_ctrl_handler), ptr::null())
    };
    if handle.is_null() {
        return;
    }
    STATUS_HANDLE.store(handle as usize, Ordering::Release);
    report_service_status(SERVICE_START_PENDING, 0, 3_000);

    let data_dir = SERVICE_DATA_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
    let _ = fs::create_dir_all(&data_dir);
    let _ = ensure_sas_token(&data_dir);

    let (broker_done_tx, broker_done_rx) = mpsc::channel();
    let broker_dir = data_dir.clone();
    let broker_thread = thread::Builder::new()
        .name("rf-sas-broker".to_owned())
        .spawn(move || {
            run_sas_broker(&broker_dir);
            let _ = broker_done_tx.send(());
        })
        .ok();

    report_service_status(
        SERVICE_RUNNING,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
        0,
    );

    supervise_console_worker(&data_dir);

    report_service_status(SERVICE_STOP_PENDING, 0, 5_000);
    SIGNAL.request_stop();
    poke_sas_broker_pipe();
    if let Some(join) = broker_thread {
        let initial_wait = Duration::from_millis(200);
        let remaining = BROKER_JOIN_TIMEOUT.saturating_sub(initial_wait);
        let exited = broker_done_rx.recv_timeout(initial_wait).is_ok() || {
            poke_sas_broker_pipe();
            broker_done_rx.recv_timeout(remaining).is_ok()
        };
        if exited {
            let _ = join.join();
        }
    }

    report_service_status(SERVICE_STOPPED, 0, 0);
}

/// 入口：作为 Windows 服务进程连接 SCM 并运行 `service_main` 调度循环。
pub fn run_dispatcher(data_dir: Option<PathBuf>) -> Result<(), String> {
    let dir = data_dir.unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
    let _ = SERVICE_DATA_DIR.set(dir);

    let mut name_w = to_wide_null(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name_w.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: `table` 以全零表项结尾，`name_w` 在 `StartServiceCtrlDispatcherW` 返回前保持存活。
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        Err(format!(
            "启动 Windows 服务调度器失败（需由服务控制管理器 SCM 启动）：{}",
            last_error()
        ))
    } else {
        Ok(())
    }
}

fn build_pipe_security_descriptor() -> Option<LocalMemGuard> {
    let sddl_w = to_wide_null(SAS_PIPE_SDDL);
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `sddl_w` 为以 NUL 结尾的有效 SDDL UTF-16 字符串，`sd` 为有效输出指针。
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        None
    } else {
        LocalMemGuard::new(sd)
    }
}

fn parse_sas_request(raw: &str) -> Option<&str> {
    let line = raw.trim_end_matches(['\r', '\n']);
    let token = line.strip_prefix("SAS1 ")?;
    if is_valid_token(token) {
        Some(token)
    } else {
        None
    }
}

fn handle_sas_request(raw: &[u8], data_dir: &Path, last_sas: &mut Option<Instant>) -> &'static [u8] {
    let Ok(text) = std::str::from_utf8(raw) else {
        return b"ERR:invalid_utf8\n";
    };
    let Some(provided) = parse_sas_request(text) else {
        return b"ERR:bad_request\n";
    };
    let Ok(expected) = read_sas_token(data_dir) else {
        return b"ERR:token_unavailable\n";
    };
    if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return b"ERR:unauthorized\n";
    }
    if last_sas.is_some_and(|t| t.elapsed() < SAS_RATE_LIMIT) {
        return b"ERR:rate_limited\n";
    }
    match crate::invoke_send_sas() {
        Ok(()) => {
            *last_sas = Some(Instant::now());
            b"OK\n"
        }
        Err(_) => b"ERR:send_sas_failed\n",
    }
}

fn run_sas_broker(data_dir: &Path) {
    let pipe_w = to_wide_null(SAS_PIPE_NAME);
    let mut last_sas: Option<Instant> = None;

    while !SIGNAL.is_stopping() {
        let Some(sd) = build_pipe_security_descriptor() else {
            thread::sleep(Duration::from_millis(500));
            continue;
        };
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.as_sd(),
            bInheritHandle: 0,
        };
        // SAFETY: `pipe_w` 以 NUL 结尾，`sa` 指向存活的安全描述符 `sd`。
        let raw_pipe = unsafe {
            CreateNamedPipeW(
                pipe_w.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
                SAS_PIPE_MAX_INSTANCES,
                SAS_PIPE_BUF_SIZE,
                SAS_PIPE_BUF_SIZE,
                1_000,
                &raw const sa,
            )
        };
        let Some(pipe) = HandleGuard::new(raw_pipe) else {
            thread::sleep(Duration::from_millis(200));
            continue;
        };
        drop(sd);

        while !SIGNAL.is_stopping() {
            // SAFETY: `pipe` 为有效命名管道服务端句柄，同步等待客户端连接。
            let connected = unsafe { ConnectNamedPipe(pipe.as_raw(), ptr::null_mut()) };
            if connected == 0 && last_error() != ERROR_PIPE_CONNECTED {
                break;
            }
            if SIGNAL.is_stopping() {
                // SAFETY: `pipe` 处于已连接状态，断开当前客户端连接。
                let _ = unsafe { DisconnectNamedPipe(pipe.as_raw()) };
                return;
            }
            let mut buf = [0u8; SAS_PIPE_BUF_SIZE as usize];
            let mut read_bytes: u32 = 0;
            // SAFETY: `pipe` 已连接，`buf` 可写 `buf.len()` 字节，`read_bytes` 为有效输出指针。
            let read_ok = unsafe {
                ReadFile(
                    pipe.as_raw(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut read_bytes,
                    ptr::null_mut(),
                )
            };
            if read_ok != 0 && read_bytes > 0 {
                let slice = &buf[..usize::min(read_bytes as usize, buf.len())];
                let reply = handle_sas_request(slice, data_dir, &mut last_sas);
                let mut written: u32 = 0;
                // SAFETY: `pipe` 已连接，`reply` 为有效只读字节切片，`written` 为有效输出指针。
                let _ = unsafe {
                    WriteFile(
                        pipe.as_raw(),
                        reply.as_ptr(),
                        reply.len() as u32,
                        &mut written,
                        ptr::null_mut(),
                    )
                };
                // SAFETY: `pipe` 有效，等待客户端读取完响应缓冲区。
                let _ = unsafe { FlushFileBuffers(pipe.as_raw()) };
            }
            // SAFETY: `pipe` 有效，断开本次客户端以便复用管道实例。
            let _ = unsafe { DisconnectNamedPipe(pipe.as_raw()) };
        }
    }
}

fn poke_sas_broker_pipe() {
    let pipe_w = to_wide_null(SAS_PIPE_NAME);
    // SAFETY: `pipe_w` 以 NUL 结尾；打开自身命名管道并立即关闭，用于唤醒阻塞中的 `ConnectNamedPipe`。
    let raw = unsafe {
        CreateFileW(
            pipe_w.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    let _ = HandleGuard::new(raw);
}

struct ChildWorker {
    session_id: u32,
    process: HandleGuard,
}

impl ChildWorker {
    fn is_alive(&self) -> bool {
        let mut exit_code: u32 = 0;
        // SAFETY: `self.process` 为有效进程句柄，`exit_code` 为有效输出指针。
        let ok = unsafe { GetExitCodeProcess(self.process.as_raw(), &mut exit_code) };
        ok != 0 && exit_code == STILL_ACTIVE as u32
    }

    fn terminate(self) {
        if self.is_alive() {
            // SAFETY: `self.process` 为本服务创建的有效子进程句柄，停止时请求立即终止。
            let _ = unsafe { TerminateProcess(self.process.as_raw(), 0) };
            // SAFETY: `self.process` 有效，最多等待 2 秒确认退出。
            let _ = unsafe { WaitForSingleObject(self.process.as_raw(), CHILD_TERMINATE_WAIT_MS) };
        }
    }
}

fn spawn_console_worker(session_id: u32, data_dir: &Path) -> Result<ChildWorker, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let cmd = build_worker_cmd_line(&exe, data_dir)?;
    let exe_w = os_to_wide_null(exe.as_os_str());
    let mut cmd_w = to_wide_null(&cmd);
    let mut desktop_w = to_wide_null(r"winsta0\default");

    // SAFETY: 获取当前服务进程伪句柄，无需关闭。
    let current_proc = unsafe { GetCurrentProcess() };
    let mut raw_token: HANDLE = ptr::null_mut();
    let access = TOKEN_DUPLICATE
        | TOKEN_ASSIGN_PRIMARY
        | TOKEN_QUERY
        | TOKEN_ADJUST_DEFAULT
        | TOKEN_ADJUST_SESSIONID;
    // SAFETY: `current_proc` 为有效伪句柄，`raw_token` 为有效输出指针。
    let opened = unsafe { OpenProcessToken(current_proc, access, &mut raw_token) };
    let Some(token) = (opened != 0).then(|| HandleGuard::new(raw_token)).flatten() else {
        return Err(format!("无法打开当前进程令牌：{}", last_error()));
    };

    let mut raw_dup: HANDLE = ptr::null_mut();
    // SAFETY: `token` 有效，`raw_dup` 为有效输出指针，复制为新的主令牌。
    let dup_ok = unsafe {
        DuplicateTokenEx(
            token.as_raw(),
            MAXIMUM_ALLOWED,
            ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut raw_dup,
        )
    };
    let Some(dup) = (dup_ok != 0).then(|| HandleGuard::new(raw_dup)).flatten() else {
        return Err(format!("无法复制 SYSTEM 主令牌：{}", last_error()));
    };

    // SAFETY: `dup` 为有效主令牌，`session_id` 为 `u32` 且与 `TokenSessionId` 大小一致。
    let set_ok = unsafe {
        SetTokenInformation(
            dup.as_raw(),
            TokenSessionId,
            (&raw const session_id).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    if set_ok == 0 {
        return Err(format!("设置 worker 会话 ID 失败：{}", last_error()));
    }

    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: desktop_w.as_mut_ptr(),
        ..STARTUPINFOW::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: `dup` 为有效主令牌，`exe_w`、`cmd_w`、`desktop_w` 均以 NUL 结尾且在调用期间存活（`cmd_w` 可写）。
    let created = unsafe {
        CreateProcessAsUserW(
            dup.as_raw(),
            exe_w.as_ptr(),
            cmd_w.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_NO_WINDOW,
            ptr::null(),
            ptr::null(),
            &raw const si,
            &raw mut pi,
        )
    };
    if created == 0 {
        return Err(format!("在会话 {session_id} 中启动 worker 失败：{}", last_error()));
    }
    let _ = HandleGuard::new(pi.hThread);
    let Some(process) = HandleGuard::new(pi.hProcess) else {
        return Err("CreateProcessAsUserW 返回空进程句柄".to_owned());
    };
    Ok(ChildWorker {
        session_id,
        process,
    })
}

fn supervise_console_worker(data_dir: &Path) {
    let mut child: Option<ChildWorker> = None;
    let mut last_seq: u64 = 0;
    let mut last_spawn_fail: Option<Instant> = None;

    while !SIGNAL.is_stopping() {
        // SAFETY: `WTSGetActiveConsoleSessionId` 无参数，返回当前控制台会话 ID。
        let sid = unsafe { WTSGetActiveConsoleSessionId() };
        if child.as_ref().is_some_and(|c| !c.is_alive()) {
            child = None;
        }
        if sid != INVALID_SESSION_ID {
            let session_changed = child.as_ref().is_some_and(|c| c.session_id != sid);
            if session_changed {
                last_spawn_fail = None;
            }
            if (child.is_none() || session_changed)
                && last_spawn_fail.is_none_or(|t| t.elapsed() >= SPAWN_RETRY_BACKOFF)
            {
                if let Some(old) = child.take() {
                    old.terminate();
                }
                match spawn_console_worker(sid, data_dir) {
                    Ok(worker) => {
                        child = Some(worker);
                        last_spawn_fail = None;
                    }
                    Err(_) => {
                        last_spawn_fail = Some(Instant::now());
                    }
                }
            }
        }
        if SIGNAL.wait_or_stop(&mut last_seq, SUPERVISOR_POLL_INTERVAL) {
            break;
        }
    }

    if let Some(old) = child.take() {
        old.terminate();
    }
}

fn desktop_name(desk: HDESK) -> Option<Vec<u16>> {
    if desk.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 256];
    let mut needed: u32 = 0;
    let byte_len = (buf.len() * std::mem::size_of::<u16>()) as u32;
    // SAFETY: `desk` 为有效桌面句柄，`buf` 可写 `byte_len` 字节，`needed` 为有效输出指针。
    let ok = unsafe {
        GetUserObjectInformationW(
            desk,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            byte_len,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let words = (needed as usize / std::mem::size_of::<u16>()).min(buf.len());
    buf.truncate(words);
    Some(buf)
}

/// 将当前线程绑定到活动输入桌面（如 `Default` 与 `Winlogon` 锁屏/UAC 之间切换）。
/// 若桌面名称未变化或调用失败（例如线程持有 GUI 窗口），返回 `false`；切换成功返回 `true`。
pub(crate) fn sync_thread_to_input_desktop() -> bool {
    // SAFETY: 请求打开当前活动输入桌面，返回句柄由 `DesktopGuard` 关闭。
    let raw_input = unsafe { OpenInputDesktop(0, 0, DESKTOP_SYNC_ACCESS) };
    let Some(input) = DesktopGuard::new(raw_input) else {
        return false;
    };
    // SAFETY: 读取当前线程 ID，无副作用。
    let tid = unsafe { GetCurrentThreadId() };
    // SAFETY: 读取当前线程绑定的桌面句柄；按 Win32 文档不得关闭该返回值。
    let current = unsafe { GetThreadDesktop(tid) };
    if let (Some(in_name), Some(cur_name)) = (desktop_name(input.as_raw()), desktop_name(current))
        && in_name == cur_name
    {
        return false;
    }
    // SAFETY: `input` 为有效桌面句柄；`SetThreadDesktop` 成功后系统持有独立引用，随后关闭 `input` 安全。
    let switched = unsafe { SetThreadDesktop(input.as_raw()) };
    switched != 0
}

/// 通过本机 `RustFlowsService` 的 SAS 代理命名管道请求发送 `Ctrl+Alt+Del`。
pub(crate) fn request_sas_via_broker(data_dir: &Path) -> Result<(), String> {
    let token = read_sas_token(data_dir)?;
    let pipe_w = to_wide_null(SAS_PIPE_NAME);
    // SAFETY: `pipe_w` 为以 NUL 结尾的有效命名管道路径。
    let ready = unsafe { WaitNamedPipeW(pipe_w.as_ptr(), SAS_WAIT_PIPE_MS) };
    if ready == 0 {
        return Err(format!("SAS 代理服务未就绪：{}", last_error()));
    }
    let mut pipe = OpenOptions::new()
        .read(true)
        .write(true)
        .open(SAS_PIPE_NAME)
        .map_err(|e| format!("无法连接 SAS 代理管道：{e}"))?;
    pipe.write_all(format!("SAS1 {token}\n").as_bytes())
        .and_then(|()| pipe.flush())
        .map_err(|e| format!("发送 SAS 请求失败：{e}"))?;
    let mut buf = [0u8; SAS_PIPE_BUF_SIZE as usize];
    let n = pipe
        .read(&mut buf)
        .map_err(|e| format!("读取 SAS 响应失败：{e}"))?;
    let resp = std::str::from_utf8(&buf[..n])
        .unwrap_or("")
        .trim();
    if resp == "OK" {
        Ok(())
    } else if let Some(msg) = resp.strip_prefix("ERR:") {
        Err(format!("SAS 代理拒绝请求：{msg}"))
    } else {
        Err("SAS 代理返回无效响应".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_quoted_command_lines_without_unattended() {
        let exe = Path::new(r"C:\Program Files\RustFlows\rustflows.exe");
        let dir = Path::new(r"C:\ProgramData\RustFlows");
        assert_eq!(
            build_service_bin_path(exe, dir).as_deref(),
            Ok(r#""C:\Program Files\RustFlows\rustflows.exe" service run --data-dir "C:\ProgramData\RustFlows""#)
        );
        let worker = build_worker_cmd_line(exe, dir);
        assert_eq!(
            worker.as_deref(),
            Ok(r#""C:\Program Files\RustFlows\rustflows.exe" agent --enable-view --port 47802 --data-dir "C:\ProgramData\RustFlows""#)
        );
        assert!(!worker.unwrap_or_default().contains("--unattended"));
    }

    #[test]
    fn rejects_quotes_in_paths() {
        let bad = Path::new(r#"C:\bad"path\rustflows.exe"#);
        let dir = Path::new(r"C:\ProgramData\RustFlows");
        assert!(build_service_bin_path(bad, dir).is_err());
        assert!(build_worker_cmd_line(dir, bad).is_err());
    }

    #[test]
    fn parses_and_compares_tokens() {
        let hex = encode_hex(&[0xab; SAS_TOKEN_BYTES]);
        assert!(is_valid_token(&hex));
        assert_eq!(parse_sas_request(&format!("SAS1 {hex}\n")), Some(hex.as_str()));
        assert_eq!(parse_sas_request("SAS1 short\n"), None);
        assert!(constant_time_eq(hex.as_bytes(), hex.as_bytes()));
        assert!(!constant_time_eq(hex.as_bytes(), b"different"));
    }
}
