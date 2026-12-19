//! Windows 音频支持（Core Audio / WASAPI）：
//! - 系统主输出音量控制（`IAudioEndpointVolume`）；
//! - 系统输出环回采集（[`WasapiCapture`]，48 kHz 立体声交错 `i16` PCM）；
//! - 低延迟音频播放输出（[`WasapiPlayback`]，48 kHz 立体声交错 `i16` PCM）。
//!
//! 通过极简的 `#[repr(C)]` COM 虚表调用 `IMMDeviceEnumerator` / `IMMDevice` /
//! `IAudioEndpointVolume` / `IAudioClient` / `IAudioCaptureClient` / `IAudioRenderClient`，
//! 不引入额外的 `windows-sys` 音频 feature。所有 COM 接口指针与线程单元初始化均由 RAII 守卫
//! 在作用域结束时按正确顺序释放。

use std::collections::VecDeque;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::mem::{offset_of, size_of};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rf_platform_api::{
    AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, AudioCapture, AudioFormat,
    AudioPlayback, AudioVolume, PlatformError,
};
use windows_sys::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows_sys::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows_sys::core::{BOOL, GUID, HRESULT, IUnknown_Vtbl};

/// `CLSID_MMDeviceEnumerator` (`BCDE0395-E52F-467C-8E3D-C4579291692E`)。
const CLSID_MMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
/// `IID_IMMDeviceEnumerator` (`A95664D2-9614-4F35-A746-DE8DB63617E6`)。
const IID_IMMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xa95664d2_9614_4f35_a746_de8db63617e6);
/// `IID_IAudioEndpointVolume` (`5CDF2C82-841E-4546-9722-0CF74078229A`)。
const IID_IAUDIO_ENDPOINT_VOLUME: GUID = GUID::from_u128(0x5cdf2c82_841e_4546_9722_0cf74078229a);
/// `IID_IAudioClient` (`1CB9AD4C-DBFA-4c32-B178-C2F568A703B2`)。
const IID_IAUDIO_CLIENT: GUID = GUID::from_u128(0x1cb9ad4c_dbfa_4c32_b178_c2f568a703b2);
/// `IID_IAudioCaptureClient` (`C8ADBD64-E71E-48a0-A4DE-185C395CD317`)。
const IID_IAUDIO_CAPTURE_CLIENT: GUID = GUID::from_u128(0xc8adbd64_e71e_48a0_a4de_185c395cd317);
/// `IID_IAudioRenderClient` (`F294ACFC-3146-4483-A7BF-ADDCA7C260E2`)。
const IID_IAUDIO_RENDER_CLIENT: GUID = GUID::from_u128(0xf294acfc_3146_4483_a7bf_addca7c260e2);

/// `E_NOINTERFACE` (`0x80004002`)。
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as HRESULT;
/// `AUDCLNT_S_BUFFER_EMPTY` (`0x08890001`)。
const AUDCLNT_S_BUFFER_EMPTY: HRESULT = 0x0889_0001_u32 as HRESULT;

/// `EDataFlow::eRender`。
const E_RENDER: i32 = 0;
/// `ERole::eConsole`。
const E_CONSOLE: i32 = 0;

/// `AUDCLNT_SHAREMODE_SHARED`。
const AUDCLNT_SHAREMODE_SHARED: i32 = 0;
/// `AUDCLNT_STREAMFLAGS_LOOPBACK`。
const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
/// `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`。
const AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM: u32 = 0x8000_0000;
/// `AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY`。
const AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY: u32 = 0x0800_0000;
/// `AUDCLNT_BUFFERFLAGS_SILENT`。
const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 2;
/// `WAVE_FORMAT_PCM`。
const WAVE_FORMAT_PCM: u16 = 1;

/// 环回采集缓冲时长（40 ms，单位 100 ns）。
const CAPTURE_BUFFER_HNS: i64 = 400_000;
/// 播放缓冲时长（60 ms，单位 100 ns）。
const PLAYBACK_BUFFER_HNS: i64 = 600_000;
/// 采集队列最多保留的包数（超出时丢弃最旧）。
const MAX_CAPTURE_CHUNKS: usize = 12;
/// 播放队列最多保留的交错样本数（约 160 ms @ 48 kHz 立体声 = 15,360 样本）。
const MAX_PLAYBACK_SAMPLES: usize = AUDIO_FRAME_SAMPLES * (AUDIO_CHANNELS as usize) * 8;
/// 音频工作线程轮询间隔。
const AUDIO_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// `WAVEFORMATEX`（`mmreg.h`，按 1 字节对齐打包，共 18 字节）。
#[repr(C, packed(1))]
#[derive(Clone, Copy)]
struct WaveFormatEx {
    w_format_tag: u16,
    n_channels: u16,
    n_samples_per_sec: u32,
    n_avg_bytes_per_sec: u32,
    n_block_align: u16,
    w_bits_per_sample: u16,
    cb_size: u16,
}

const _: () = assert!(size_of::<WaveFormatEx>() == 18);

fn pcm_format() -> WaveFormatEx {
    let bits: u16 = 16;
    let block_align = AUDIO_CHANNELS * (bits / 8);
    WaveFormatEx {
        w_format_tag: WAVE_FORMAT_PCM,
        n_channels: AUDIO_CHANNELS,
        n_samples_per_sec: AUDIO_SAMPLE_RATE,
        n_avg_bytes_per_sec: AUDIO_SAMPLE_RATE * u32::from(block_align),
        n_block_align: block_align,
        w_bits_per_sample: bits,
        cb_size: 0,
    }
}

/// `IMMDeviceEnumerator` 虚表（`mmdeviceapi.h`），仅声明到槽位 4。
#[repr(C)]
struct IMMDeviceEnumeratorVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3: EnumAudioEndpoints
    _enum_audio_endpoints: *const c_void,
    // 槽位 4: GetDefaultAudioEndpoint
    get_default_audio_endpoint: unsafe extern "system" fn(
        this: *mut c_void,
        data_flow: i32,
        role: i32,
        endpoint: *mut *mut c_void,
    ) -> HRESULT,
}

/// `IMMDevice` 虚表（`mmdeviceapi.h`），仅声明到槽位 3。
#[repr(C)]
struct IMMDeviceVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3: Activate
    activate: unsafe extern "system" fn(
        this: *mut c_void,
        iid: *const GUID,
        cls_ctx: u32,
        activation_params: *mut c_void,
        interface: *mut *mut c_void,
    ) -> HRESULT,
}

/// `IAudioEndpointVolume` 虚表（`endpointvolume.h`），仅声明到槽位 15。
#[repr(C)]
struct IAudioEndpointVolumeVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3: RegisterControlChangeNotify
    _register_control_change_notify: *const c_void,
    // 槽位 4: UnregisterControlChangeNotify
    _unregister_control_change_notify: *const c_void,
    // 槽位 5: GetChannelCount
    _get_channel_count: *const c_void,
    // 槽位 6: SetMasterVolumeLevel
    _set_master_volume_level: *const c_void,
    // 槽位 7: SetMasterVolumeLevelScalar
    set_master_volume_level_scalar: unsafe extern "system" fn(
        this: *mut c_void,
        level: f32,
        event_context: *const GUID,
    ) -> HRESULT,
    // 槽位 8: GetMasterVolumeLevel
    _get_master_volume_level: *const c_void,
    // 槽位 9: GetMasterVolumeLevelScalar
    get_master_volume_level_scalar:
        unsafe extern "system" fn(this: *mut c_void, level: *mut f32) -> HRESULT,
    // 槽位 10: SetChannelVolumeLevel
    _set_channel_volume_level: *const c_void,
    // 槽位 11: SetChannelVolumeLevelScalar
    _set_channel_volume_level_scalar: *const c_void,
    // 槽位 12: GetChannelVolumeLevel
    _get_channel_volume_level: *const c_void,
    // 槽位 13: GetChannelVolumeLevelScalar
    _get_channel_volume_level_scalar: *const c_void,
    // 槽位 14: SetMute
    set_mute: unsafe extern "system" fn(
        this: *mut c_void,
        mute: BOOL,
        event_context: *const GUID,
    ) -> HRESULT,
    // 槽位 15: GetMute
    get_mute: unsafe extern "system" fn(this: *mut c_void, mute: *mut BOOL) -> HRESULT,
}

/// `IAudioClient` 虚表（`audioclient.h`），槽位 0..=14。
#[repr(C)]
struct IAudioClientVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3: Initialize
    initialize: unsafe extern "system" fn(
        this: *mut c_void,
        share_mode: i32,
        stream_flags: u32,
        hns_buffer_duration: i64,
        hns_periodicity: i64,
        format: *const WaveFormatEx,
        audio_session_guid: *const GUID,
    ) -> HRESULT,
    // 槽位 4: GetBufferSize
    get_buffer_size: unsafe extern "system" fn(this: *mut c_void, num_frames: *mut u32) -> HRESULT,
    // 槽位 5: GetStreamLatency
    _get_stream_latency: *const c_void,
    // 槽位 6: GetCurrentPadding
    get_current_padding:
        unsafe extern "system" fn(this: *mut c_void, num_padding_frames: *mut u32) -> HRESULT,
    // 槽位 7..=9: IsFormatSupported, GetMixFormat, GetDevicePeriod
    _pad_07_09: [*const c_void; 3],
    // 槽位 10: Start
    start: unsafe extern "system" fn(this: *mut c_void) -> HRESULT,
    // 槽位 11: Stop
    stop: unsafe extern "system" fn(this: *mut c_void) -> HRESULT,
    // 槽位 12..=13: Reset, SetEventHandle
    _pad_12_13: [*const c_void; 2],
    // 槽位 14: GetService
    get_service: unsafe extern "system" fn(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT,
}

/// `IAudioCaptureClient` 虚表（`audioclient.h`），槽位 0..=5。
#[repr(C)]
struct IAudioCaptureClientVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3: GetBuffer
    get_buffer: unsafe extern "system" fn(
        this: *mut c_void,
        data: *mut *mut u8,
        num_frames_to_read: *mut u32,
        flags: *mut u32,
        device_position: *mut u64,
        qpc_position: *mut u64,
    ) -> HRESULT,
    // 槽位 4: ReleaseBuffer
    release_buffer: unsafe extern "system" fn(this: *mut c_void, num_frames_read: u32) -> HRESULT,
    // 槽位 5: GetNextPacketSize
    get_next_packet_size:
        unsafe extern "system" fn(this: *mut c_void, num_frames_in_next_packet: *mut u32) -> HRESULT,
}

/// `IAudioRenderClient` 虚表（`audioclient.h`），槽位 0..=4。
#[repr(C)]
struct IAudioRenderClientVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3: GetBuffer
    get_buffer: unsafe extern "system" fn(
        this: *mut c_void,
        num_frames_requested: u32,
        data: *mut *mut u8,
    ) -> HRESULT,
    // 槽位 4: ReleaseBuffer
    release_buffer: unsafe extern "system" fn(
        this: *mut c_void,
        num_frames_written: u32,
        flags: u32,
    ) -> HRESULT,
}

const _: () = {
    const PTR: usize = size_of::<*const c_void>();
    assert!(offset_of!(IAudioClientVtbl, initialize) == 3 * PTR);
    assert!(offset_of!(IAudioClientVtbl, get_buffer_size) == 4 * PTR);
    assert!(offset_of!(IAudioClientVtbl, get_current_padding) == 6 * PTR);
    assert!(offset_of!(IAudioClientVtbl, start) == 10 * PTR);
    assert!(offset_of!(IAudioClientVtbl, stop) == 11 * PTR);
    assert!(offset_of!(IAudioClientVtbl, get_service) == 14 * PTR);
    assert!(offset_of!(IAudioCaptureClientVtbl, get_buffer) == 3 * PTR);
    assert!(offset_of!(IAudioCaptureClientVtbl, release_buffer) == 4 * PTR);
    assert!(offset_of!(IAudioCaptureClientVtbl, get_next_packet_size) == 5 * PTR);
    assert!(offset_of!(IAudioRenderClientVtbl, get_buffer) == 3 * PTR);
    assert!(offset_of!(IAudioRenderClientVtbl, release_buffer) == 4 * PTR);
};

/// 线程 COM 初始化守卫；仅在本守卫实际成功初始化（`S_OK` / `S_FALSE`）时反初始化。
pub(crate) struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub(crate) fn init() -> Result<Self, PlatformError> {
        // SAFETY: 在当前线程初始化多线程 COM 单元（MTA），保留参数必须为 null。
        let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_MULTITHREADED as u32) };
        if hr >= 0 {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // 线程已由调用方以其他并发模型（如 STA）初始化，按 Win32 文档不得调用 CoUninitialize。
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(hr_err("COM 初始化", "CoInitializeEx", hr))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: 与本线程此前返回成功 HRESULT 的 CoInitializeEx 配对调用。
            unsafe { CoUninitialize() };
        }
    }
}

/// 持有一次 COM 引用计数的接口指针包装，丢弃时调用 `IUnknown::Release`。
pub(crate) struct ComPtr<V> {
    raw: NonNull<c_void>,
    _marker: PhantomData<V>,
}

impl<V> ComPtr<V> {
    /// # Safety
    /// 若 `raw` 非空，必须指向存活的 COM 对象，其首字段为 `V` 类型（以 `IUnknown_Vtbl` 开头）的
    /// 静态虚表指针，且调用方将一次 `AddRef` 引用计数所有权移交给本包装。
    pub(crate) unsafe fn from_raw(raw: *mut c_void) -> Option<Self> {
        NonNull::new(raw).map(|raw| Self {
            raw,
            _marker: PhantomData,
        })
    }

    pub(crate) fn as_ptr(&self) -> *mut c_void {
        self.raw.as_ptr()
    }

    pub(crate) fn vtbl(&self) -> &V {
        let vtbl_slot = self.raw.as_ptr().cast::<*const V>();
        // SAFETY: `ComPtr` 持有存活的 COM 对象，首字段指向该接口的虚表。
        let vtbl_ptr = unsafe { *vtbl_slot };
        // SAFETY: `vtbl_ptr` 指向 COM 对象在存活期间不可变且合法对齐的虚表。
        unsafe { &*vtbl_ptr }
    }

    /// # Safety
    /// 调用方必须保证 `U` 是以 `IUnknown_Vtbl` 开头且与 `iid` 精确匹配的 COM 接口虚表布局。
    pub(crate) unsafe fn query_interface<U>(&self, iid: &GUID) -> Result<ComPtr<U>, HRESULT> {
        let vtbl_slot = self.raw.as_ptr().cast::<*const IUnknown_Vtbl>();
        // SAFETY: 所有由 `ComPtr` 管理的 COM 接口均继承自 `IUnknown`，首字段兼容 `IUnknown_Vtbl`。
        let vtbl_ptr = unsafe { *vtbl_slot };
        // SAFETY: `vtbl_ptr` 指向存活且合法对齐的 COM 虚表。
        let qi = unsafe { (*vtbl_ptr).QueryInterface };
        let mut out: *mut c_void = ptr::null_mut();
        // SAFETY: `self.raw` 为有效 COM 对象，`iid` 指向有效 GUID，`out` 为可写输出指针。
        let hr = unsafe { qi(self.raw.as_ptr(), iid, &mut out) };
        if hr < 0 {
            return Err(hr);
        }
        // SAFETY: QueryInterface 成功返回，且调用方保证 `U` 与 `iid` 对应的 COM 虚表匹配。
        unsafe { ComPtr::from_raw(out) }.ok_or(E_NOINTERFACE)
    }
}

impl<V> Drop for ComPtr<V> {
    fn drop(&mut self) {
        let vtbl_slot = self.raw.as_ptr().cast::<*const IUnknown_Vtbl>();
        // SAFETY: 所有由 `ComPtr` 管理的 COM 接口均继承自 `IUnknown`，首字段兼容 `IUnknown_Vtbl`。
        let vtbl_ptr = unsafe { *vtbl_slot };
        // SAFETY: `vtbl_ptr` 指向存活且合法对齐的 COM 虚表。
        let release = unsafe { (*vtbl_ptr).Release };
        // SAFETY: 释放本 `ComPtr` 独占持有的一次 COM 引用计数。
        let _ = unsafe { release(self.raw.as_ptr()) };
    }
}

fn open_default_render_device(scope: &str) -> Result<ComPtr<IMMDeviceVtbl>, PlatformError> {
    let mut enum_raw: *mut c_void = ptr::null_mut();
    // SAFETY: CLSID 与 IID 均为有效常量指针，enum_raw 为可写输出指针。
    let hr = unsafe {
        CoCreateInstance(
            &CLSID_MMDEVICE_ENUMERATOR,
            ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMMDEVICE_ENUMERATOR,
            &mut enum_raw,
        )
    };
    check_hr(scope, "CoCreateInstance(MMDeviceEnumerator)", hr)?;
    // SAFETY: CoCreateInstance 成功返回后，enum_raw 为带引用计数的 IMMDeviceEnumerator 指针。
    let enumerator: ComPtr<IMMDeviceEnumeratorVtbl> = unsafe { ComPtr::from_raw(enum_raw) }
        .ok_or_else(|| PlatformError::Failed("MMDeviceEnumerator 返回空指针".to_owned()))?;

    let mut dev_raw: *mut c_void = ptr::null_mut();
    let get_default = enumerator.vtbl().get_default_audio_endpoint;
    // SAFETY: enumerator 为有效 IMMDeviceEnumerator，dev_raw 为可写输出指针。
    let hr = unsafe { get_default(enumerator.as_ptr(), E_RENDER, E_CONSOLE, &mut dev_raw) };
    check_hr(scope, "IMMDeviceEnumerator::GetDefaultAudioEndpoint", hr)?;
    // SAFETY: GetDefaultAudioEndpoint 成功返回后，dev_raw 为带引用计数的 IMMDevice 指针。
    unsafe { ComPtr::from_raw(dev_raw) }
        .ok_or_else(|| PlatformError::Failed("未找到默认音频输出设备".to_owned()))
}

fn activate_audio_client(
    device: &ComPtr<IMMDeviceVtbl>,
    scope: &str,
) -> Result<ComPtr<IAudioClientVtbl>, PlatformError> {
    let mut raw: *mut c_void = ptr::null_mut();
    let activate = device.vtbl().activate;
    // SAFETY: device 为有效 IMMDevice，IID 与 raw 均有效，激活参数为 null。
    let hr = unsafe {
        activate(
            device.as_ptr(),
            &IID_IAUDIO_CLIENT,
            CLSCTX_ALL,
            ptr::null_mut(),
            &mut raw,
        )
    };
    check_hr(scope, "IMMDevice::Activate(IAudioClient)", hr)?;
    // SAFETY: Activate 成功返回后，raw 为带引用计数的 IAudioClient 指针。
    unsafe { ComPtr::from_raw(raw) }
        .ok_or_else(|| PlatformError::Failed("IAudioClient 返回空指针".to_owned()))
}

/// 默认渲染端点的音量接口。字段按声明顺序丢弃，确保 `volume` 在 `CoUninitialize` 前释放。
struct EndpointVolume {
    volume: ComPtr<IAudioEndpointVolumeVtbl>,
    _com: ComGuard,
}

impl EndpointVolume {
    fn open() -> Result<Self, PlatformError> {
        let com = ComGuard::init()?;
        let device = open_default_render_device("音量控制")?;

        let mut vol_raw: *mut c_void = ptr::null_mut();
        let activate = device.vtbl().activate;
        // SAFETY: device 为有效 IMMDevice，IID 与 vol_raw 均有效，激活参数为 null。
        let hr = unsafe {
            activate(
                device.as_ptr(),
                &IID_IAUDIO_ENDPOINT_VOLUME,
                CLSCTX_ALL,
                ptr::null_mut(),
                &mut vol_raw,
            )
        };
        check_hr("音量控制", "IMMDevice::Activate(IAudioEndpointVolume)", hr)?;
        // SAFETY: Activate 成功返回后，vol_raw 为带引用计数的 IAudioEndpointVolume 指针。
        let volume: ComPtr<IAudioEndpointVolumeVtbl> = unsafe { ComPtr::from_raw(vol_raw) }
            .ok_or_else(|| PlatformError::Failed("IAudioEndpointVolume 返回空指针".to_owned()))?;

        drop(device);
        Ok(Self { volume, _com: com })
    }

    fn read(&self) -> Result<AudioVolume, PlatformError> {
        let mut scalar: f32 = 0.0;
        let get_scalar = self.volume.vtbl().get_master_volume_level_scalar;
        // SAFETY: self.volume 为有效 IAudioEndpointVolume，scalar 为可写输出指针。
        let hr = unsafe { get_scalar(self.volume.as_ptr(), &mut scalar) };
        check_hr("音量控制", "IAudioEndpointVolume::GetMasterVolumeLevelScalar", hr)?;

        let mut muted: BOOL = 0;
        let get_mute = self.volume.vtbl().get_mute;
        // SAFETY: self.volume 为有效 IAudioEndpointVolume，muted 为可写输出指针。
        let hr = unsafe { get_mute(self.volume.as_ptr(), &mut muted) };
        check_hr("音量控制", "IAudioEndpointVolume::GetMute", hr)?;

        let percent = if scalar.is_finite() {
            (scalar.clamp(0.0, 1.0) * 100.0).round() as u8
        } else {
            0
        };
        Ok(AudioVolume {
            percent: percent.min(100),
            muted: muted != 0,
        })
    }

    fn set_percent(&self, percent: u8) -> Result<(), PlatformError> {
        let scalar = f32::from(percent.min(100)) / 100.0;
        let set_scalar = self.volume.vtbl().set_master_volume_level_scalar;
        // SAFETY: self.volume 为有效 IAudioEndpointVolume，scalar 位于 0.0..=1.0，事件上下文可为 null。
        let hr = unsafe { set_scalar(self.volume.as_ptr(), scalar, ptr::null()) };
        check_hr("音量控制", "IAudioEndpointVolume::SetMasterVolumeLevelScalar", hr)
    }

    fn set_muted(&self, muted: bool) -> Result<(), PlatformError> {
        let set_mute = self.volume.vtbl().set_mute;
        // SAFETY: self.volume 为有效 IAudioEndpointVolume，事件上下文可为 null。
        let hr = unsafe { set_mute(self.volume.as_ptr(), i32::from(muted), ptr::null()) };
        check_hr("音量控制", "IAudioEndpointVolume::SetMute", hr)
    }
}

struct CapturePacketGuard<'a> {
    client: &'a ComPtr<IAudioCaptureClientVtbl>,
    frames: u32,
}

impl Drop for CapturePacketGuard<'_> {
    fn drop(&mut self) {
        let release = self.client.vtbl().release_buffer;
        // SAFETY: 与对应 `IAudioCaptureClient::GetBuffer` 成功调用配对释放。
        let _ = unsafe { release(self.client.as_ptr(), self.frames) };
    }
}

struct RenderPacketGuard<'a> {
    client: &'a ComPtr<IAudioRenderClientVtbl>,
    frames: u32,
}

impl Drop for RenderPacketGuard<'_> {
    fn drop(&mut self) {
        let release = self.client.vtbl().release_buffer;
        // SAFETY: 与对应 `IAudioRenderClient::GetBuffer` 成功调用配对释放。
        let _ = unsafe { release(self.client.as_ptr(), self.frames, 0) };
    }
}

struct AudioClientRunner {
    client: ComPtr<IAudioClientVtbl>,
}

impl AudioClientRunner {
    fn start(client: ComPtr<IAudioClientVtbl>, scope: &str) -> Result<Self, PlatformError> {
        let start = client.vtbl().start;
        // SAFETY: `client` 为已完成 `Initialize` 的有效 `IAudioClient`。
        let hr = unsafe { start(client.as_ptr()) };
        check_hr(scope, "IAudioClient::Start", hr)?;
        Ok(Self { client })
    }
}

impl Drop for AudioClientRunner {
    fn drop(&mut self) {
        let stop = self.client.vtbl().stop;
        // SAFETY: `client` 此前已成功启动，在释放前停止流。
        let _ = unsafe { stop(self.client.as_ptr()) };
    }
}

struct CaptureSession {
    capture: ComPtr<IAudioCaptureClientVtbl>,
    _runner: AudioClientRunner,
    _com: ComGuard,
}

impl CaptureSession {
    fn open() -> Result<Self, PlatformError> {
        const SCOPE: &str = "音频环回采集";
        let com = ComGuard::init()?;
        let device = open_default_render_device(SCOPE)?;
        let client = activate_audio_client(&device, SCOPE)?;
        drop(device);

        let fmt = pcm_format();
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let initialize = client.vtbl().initialize;
        // SAFETY: `client` 为有效 `IAudioClient`，`fmt` 为有效 `WAVEFORMATEX`，会话 GUID 可为 null。
        let hr = unsafe {
            initialize(
                client.as_ptr(),
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                CAPTURE_BUFFER_HNS,
                0,
                &raw const fmt,
                ptr::null(),
            )
        };
        check_hr(SCOPE, "IAudioClient::Initialize", hr)?;

        let mut cap_raw: *mut c_void = ptr::null_mut();
        let get_service = client.vtbl().get_service;
        // SAFETY: `client` 已初始化，IID 与 `cap_raw` 均有效。
        let hr = unsafe { get_service(client.as_ptr(), &IID_IAUDIO_CAPTURE_CLIENT, &mut cap_raw) };
        check_hr(SCOPE, "IAudioClient::GetService(IAudioCaptureClient)", hr)?;
        // SAFETY: `GetService` 成功返回带引用计数的 `IAudioCaptureClient` 指针。
        let capture: ComPtr<IAudioCaptureClientVtbl> = unsafe { ComPtr::from_raw(cap_raw) }
            .ok_or_else(|| PlatformError::Failed("IAudioCaptureClient 返回空指针".to_owned()))?;

        let runner = AudioClientRunner::start(client, SCOPE)?;
        Ok(Self {
            capture,
            _runner: runner,
            _com: com,
        })
    }

    fn pump(&self, queue: &Mutex<VecDeque<Vec<i16>>>) -> bool {
        let ch = usize::from(AUDIO_CHANNELS);
        loop {
            let mut packet_frames: u32 = 0;
            let next_size = self.capture.vtbl().get_next_packet_size;
            // SAFETY: `self.capture` 为有效 `IAudioCaptureClient`，`packet_frames` 为可写输出指针。
            let hr = unsafe { next_size(self.capture.as_ptr(), &mut packet_frames) };
            if hr < 0 {
                return false;
            }
            if packet_frames == 0 {
                return true;
            }

            let mut data: *mut u8 = ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            let mut dev_pos: u64 = 0;
            let mut qpc_pos: u64 = 0;
            let get_buffer = self.capture.vtbl().get_buffer;
            // SAFETY: `self.capture` 有效，所有输出参数均为有效可写指针。
            let hr = unsafe {
                get_buffer(
                    self.capture.as_ptr(),
                    &mut data,
                    &mut num_frames,
                    &mut flags,
                    &mut dev_pos,
                    &mut qpc_pos,
                )
            };
            if hr == AUDCLNT_S_BUFFER_EMPTY {
                return true;
            }
            if hr < 0 {
                return false;
            }
            let _guard = CapturePacketGuard {
                client: &self.capture,
                frames: num_frames,
            };
            if num_frames == 0 {
                return true;
            }
            let sample_count = num_frames as usize * ch;
            let chunk = if (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data.is_null() {
                vec![0i16; sample_count]
            } else {
                let byte_len = sample_count * size_of::<i16>();
                // SAFETY: `GetBuffer` 保证在 `ReleaseBuffer` 前 `data` 至少有 `num_frames * block_align` 可读字节。
                let bytes = unsafe { std::slice::from_raw_parts(data, byte_len) };
                bytes
                    .chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]]))
                    .collect()
            };
            let mut q = queue.lock().unwrap_or_else(PoisonError::into_inner);
            while q.len() >= MAX_CAPTURE_CHUNKS {
                let _ = q.pop_front();
            }
            q.push_back(chunk);
        }
    }
}

/// WASAPI 环回音频采集（独占工作线程拥有 COM 单元，48 kHz 立体声 `i16` PCM）。
pub(crate) struct WasapiCapture {
    stop: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<Vec<i16>>>>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiCapture {
    pub(crate) fn open() -> Result<Self, PlatformError> {
        let stop = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_CAPTURE_CHUNKS)));
        let stop_bg = Arc::clone(&stop);
        let queue_bg = Arc::clone(&queue);
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("rf-win-wasapi-cap".to_owned())
            .spawn(move || match CaptureSession::open() {
                Ok(session) => {
                    let _ = ready_tx.send(Ok(()));
                    while !stop_bg.load(Ordering::Acquire) {
                        if !session.pump(&queue_bg) {
                            break;
                        }
                        thread::sleep(AUDIO_POLL_INTERVAL);
                    }
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|e| PlatformError::Failed(format!("启动音频采集线程失败：{e}")))?;

        match ready_rx.recv_timeout(std::time::Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                stop,
                queue,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
                while !thread.is_finished() && std::time::Instant::now() < deadline {
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                if thread.is_finished() {
                    let _ = thread.join();
                }
                Err(PlatformError::Failed("音频采集线程初始化超时或未就绪".to_owned()))
            }
        }
    }
}

impl AudioCapture for WasapiCapture {
    fn format(&self) -> AudioFormat {
        AudioFormat::default()
    }

    fn next_frame(&mut self) -> Option<Vec<i16>> {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }
}

impl Drop for WasapiCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
            while !t.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(5));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

struct PlaybackSession {
    render: ComPtr<IAudioRenderClientVtbl>,
    runner: AudioClientRunner,
    buffer_frames: u32,
    _com: ComGuard,
}

impl PlaybackSession {
    fn open() -> Result<Self, PlatformError> {
        const SCOPE: &str = "音频播放";
        let com = ComGuard::init()?;
        let device = open_default_render_device(SCOPE)?;
        let client = activate_audio_client(&device, SCOPE)?;
        drop(device);

        let fmt = pcm_format();
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let initialize = client.vtbl().initialize;
        // SAFETY: `client` 为有效 `IAudioClient`，`fmt` 为有效 `WAVEFORMATEX`，会话 GUID 可为 null。
        let hr = unsafe {
            initialize(
                client.as_ptr(),
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                PLAYBACK_BUFFER_HNS,
                0,
                &raw const fmt,
                ptr::null(),
            )
        };
        check_hr(SCOPE, "IAudioClient::Initialize", hr)?;

        let mut buffer_frames: u32 = 0;
        let get_buf_size = client.vtbl().get_buffer_size;
        // SAFETY: `client` 已初始化，`buffer_frames` 为可写输出指针。
        let hr = unsafe { get_buf_size(client.as_ptr(), &mut buffer_frames) };
        check_hr(SCOPE, "IAudioClient::GetBufferSize", hr)?;

        let mut render_raw: *mut c_void = ptr::null_mut();
        let get_service = client.vtbl().get_service;
        // SAFETY: `client` 已初始化，IID 与 `render_raw` 均有效。
        let hr = unsafe { get_service(client.as_ptr(), &IID_IAUDIO_RENDER_CLIENT, &mut render_raw) };
        check_hr(SCOPE, "IAudioClient::GetService(IAudioRenderClient)", hr)?;
        // SAFETY: `GetService` 成功返回带引用计数的 `IAudioRenderClient` 指针。
        let render: ComPtr<IAudioRenderClientVtbl> = unsafe { ComPtr::from_raw(render_raw) }
            .ok_or_else(|| PlatformError::Failed("IAudioRenderClient 返回空指针".to_owned()))?;

        let runner = AudioClientRunner::start(client, SCOPE)?;
        Ok(Self {
            render,
            runner,
            buffer_frames,
            _com: com,
        })
    }

    fn feed(&self, queue: &Mutex<VecDeque<i16>>, scratch: &mut Vec<i16>) -> bool {
        let mut padding: u32 = 0;
        let get_padding = self.runner.client.vtbl().get_current_padding;
        // SAFETY: `client` 为有效 `IAudioClient`，`padding` 为可写输出指针。
        let hr = unsafe { get_padding(self.runner.client.as_ptr(), &mut padding) };
        if hr < 0 {
            return false;
        }
        let avail = self.buffer_frames.saturating_sub(padding) as usize;
        if avail == 0 {
            return true;
        }
        let ch = usize::from(AUDIO_CHANNELS);
        scratch.clear();
        {
            let mut q = queue.lock().unwrap_or_else(PoisonError::into_inner);
            let queued_frames = q.len() / ch;
            let frames = avail.min(queued_frames);
            if frames == 0 {
                return true;
            }
            scratch.extend(q.drain(..(frames * ch)));
        }
        let frames = (scratch.len() / ch) as u32;
        let mut dst: *mut u8 = ptr::null_mut();
        let get_buffer = self.render.vtbl().get_buffer;
        // SAFETY: `self.render` 有效，`frames <= avail`，`dst` 为可写输出指针。
        let hr = unsafe { get_buffer(self.render.as_ptr(), frames, &mut dst) };
        if hr < 0 {
            return false;
        }
        if dst.is_null() {
            let _guard = RenderPacketGuard {
                client: &self.render,
                frames: 0,
            };
            return true;
        }
        let _guard = RenderPacketGuard {
            client: &self.render,
            frames,
        };
        let byte_len = scratch.len() * size_of::<i16>();
        // SAFETY: `GetBuffer` 保证在 `ReleaseBuffer` 前 `dst` 至少有 `frames * block_align` 可写字节。
        let out = unsafe { std::slice::from_raw_parts_mut(dst, byte_len) };
        for (dst_px, &sample) in out.chunks_exact_mut(2).zip(scratch.iter()) {
            dst_px.copy_from_slice(&sample.to_le_bytes());
        }
        true
    }
}

/// WASAPI 实时音频播放（独占工作线程拥有 COM 单元，队列上限约 160 ms 防延迟累积）。
pub(crate) struct WasapiPlayback {
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<i16>>>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiPlayback {
    pub(crate) fn open() -> Result<Self, PlatformError> {
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_PLAYBACK_SAMPLES)));
        let stop_bg = Arc::clone(&stop);
        let failed_bg = Arc::clone(&failed);
        let queue_bg = Arc::clone(&queue);
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("rf-win-wasapi-play".to_owned())
            .spawn(move || match PlaybackSession::open() {
                Ok(session) => {
                    let _ = ready_tx.send(Ok(()));
                    let mut scratch = Vec::with_capacity(AUDIO_FRAME_SAMPLES * usize::from(AUDIO_CHANNELS) * 4);
                    while !stop_bg.load(Ordering::Acquire) {
                        if !session.feed(&queue_bg, &mut scratch) {
                            failed_bg.store(true, Ordering::Release);
                            break;
                        }
                        thread::sleep(AUDIO_POLL_INTERVAL);
                    }
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|e| PlatformError::Failed(format!("启动音频播放线程失败：{e}")))?;

        match ready_rx.recv_timeout(std::time::Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                stop,
                failed,
                queue,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
                while !thread.is_finished() && std::time::Instant::now() < deadline {
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                if thread.is_finished() {
                    let _ = thread.join();
                }
                Err(PlatformError::Failed("音频播放线程初始化超时或未就绪".to_owned()))
            }
        }
    }
}

impl AudioPlayback for WasapiPlayback {
    fn write_pcm(&mut self, samples: &[i16]) -> Result<(), PlatformError> {
        if self.failed.load(Ordering::Acquire) {
            return Err(PlatformError::Failed("WASAPI 播放设备已失效".to_owned()));
        }
        let ch = usize::from(AUDIO_CHANNELS);
        let usable = samples.len() - (samples.len() % ch);
        if usable == 0 {
            return Ok(());
        }
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        q.extend(&samples[..usable]);
        if q.len() > MAX_PLAYBACK_SAMPLES {
            let excess = q.len() - MAX_PLAYBACK_SAMPLES;
            let drop_n = excess.div_ceil(ch) * ch;
            q.drain(..drop_n);
        }
        Ok(())
    }
}

impl Drop for WasapiPlayback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
            while !t.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(5));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

fn check_hr(scope: &str, what: &str, hr: HRESULT) -> Result<(), PlatformError> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(hr_err(scope, what, hr))
    }
}

fn hr_err(scope: &str, what: &str, hr: HRESULT) -> PlatformError {
    PlatformError::Failed(format!("{scope}失败（{what}: 0x{:08X}）", hr as u32))
}

fn run_volume_op<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, PlatformError> + Send + 'static,
) -> Result<T, PlatformError> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("rf-win-vol".to_owned())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(|e| PlatformError::Failed(format!("启动音量控制线程失败：{e}")))?;
    rx.recv_timeout(Duration::from_secs(2))
        .map_err(|_| PlatformError::Failed("系统音量接口响应超时".to_owned()))?
}

pub(crate) fn system_volume() -> Option<AudioVolume> {
    run_volume_op(|| EndpointVolume::open()?.read()).ok()
}

pub(crate) fn set_system_volume(
    percent: Option<u8>,
    muted: Option<bool>,
) -> Result<AudioVolume, PlatformError> {
    run_volume_op(move || {
        let endpoint = EndpointVolume::open()?;
        if let Some(p) = percent {
            endpoint.set_percent(p)?;
        }
        if let Some(m) = muted {
            endpoint.set_muted(m)?;
        }
        endpoint.read()
    })
}

pub(crate) fn start_capture() -> Result<Box<dyn AudioCapture>, PlatformError> {
    Ok(Box::new(WasapiCapture::open()?))
}

pub(crate) fn start_playback() -> Result<Box<dyn AudioPlayback>, PlatformError> {
    Ok(Box::new(WasapiPlayback::open()?))
}
