//! Windows 系统主输出音量控制（Core Audio / `IAudioEndpointVolume`）。
//!
//! 通过极简的 `#[repr(C)]` COM 虚表调用 `IMMDeviceEnumerator` -> `IMMDevice` ->
//! `IAudioEndpointVolume`，不引入额外的 `windows-sys` 音频 feature。所有 COM 接口指针与
//! 线程单元初始化均由 RAII 守卫在作用域结束时按正确顺序释放。

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::{self, NonNull};

use rf_platform_api::{AudioVolume, PlatformError};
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

/// `EDataFlow::eRender`。
const E_RENDER: i32 = 0;
/// `ERole::eConsole`。
const E_CONSOLE: i32 = 0;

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

/// 线程 COM 初始化守卫；仅在本守卫实际成功初始化（`S_OK` / `S_FALSE`）时反初始化。
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self, PlatformError> {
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
            Err(hr_err("CoInitializeEx", hr))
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
struct ComPtr<V> {
    raw: NonNull<c_void>,
    _marker: PhantomData<V>,
}

impl<V> ComPtr<V> {
    /// # Safety
    /// 若 `raw` 非空，必须指向存活的 COM 对象，其首字段为 `V` 类型（以 `IUnknown_Vtbl` 开头）的
    /// 静态虚表指针，且调用方将一次 `AddRef` 引用计数所有权移交给本包装。
    unsafe fn from_raw(raw: *mut c_void) -> Option<Self> {
        NonNull::new(raw).map(|raw| Self {
            raw,
            _marker: PhantomData,
        })
    }

    fn as_ptr(&self) -> *mut c_void {
        self.raw.as_ptr()
    }

    fn vtbl(&self) -> &V {
        let vtbl_slot = self.raw.as_ptr().cast::<*const V>();
        // SAFETY: `ComPtr` 持有存活的 COM 对象，首字段指向该接口的虚表。
        let vtbl_ptr = unsafe { *vtbl_slot };
        // SAFETY: `vtbl_ptr` 指向 COM 对象在存活期间不可变且合法对齐的虚表。
        unsafe { &*vtbl_ptr }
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

/// 默认渲染端点的音量接口。字段按声明顺序丢弃，确保 `volume` 在 `CoUninitialize` 前释放。
struct EndpointVolume {
    volume: ComPtr<IAudioEndpointVolumeVtbl>,
    _com: ComGuard,
}

impl EndpointVolume {
    fn open() -> Result<Self, PlatformError> {
        let com = ComGuard::init()?;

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
        check_hr("CoCreateInstance(MMDeviceEnumerator)", hr)?;
        // SAFETY: CoCreateInstance 成功返回后，enum_raw 为带引用计数的 IMMDeviceEnumerator 指针。
        let enumerator: ComPtr<IMMDeviceEnumeratorVtbl> = unsafe { ComPtr::from_raw(enum_raw) }
            .ok_or_else(|| PlatformError::Failed("MMDeviceEnumerator 返回空指针".to_owned()))?;

        let mut dev_raw: *mut c_void = ptr::null_mut();
        let get_default = enumerator.vtbl().get_default_audio_endpoint;
        // SAFETY: enumerator 为有效 IMMDeviceEnumerator，dev_raw 为可写输出指针。
        let hr = unsafe { get_default(enumerator.as_ptr(), E_RENDER, E_CONSOLE, &mut dev_raw) };
        check_hr("IMMDeviceEnumerator::GetDefaultAudioEndpoint", hr)?;
        // SAFETY: GetDefaultAudioEndpoint 成功返回后，dev_raw 为带引用计数的 IMMDevice 指针。
        let device: ComPtr<IMMDeviceVtbl> = unsafe { ComPtr::from_raw(dev_raw) }
            .ok_or_else(|| PlatformError::Failed("未找到默认音频输出设备".to_owned()))?;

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
        check_hr("IMMDevice::Activate(IAudioEndpointVolume)", hr)?;
        // SAFETY: Activate 成功返回后，vol_raw 为带引用计数的 IAudioEndpointVolume 指针。
        let volume: ComPtr<IAudioEndpointVolumeVtbl> = unsafe { ComPtr::from_raw(vol_raw) }
            .ok_or_else(|| PlatformError::Failed("IAudioEndpointVolume 返回空指针".to_owned()))?;

        drop(device);
        drop(enumerator);
        Ok(Self { volume, _com: com })
    }

    fn read(&self) -> Result<AudioVolume, PlatformError> {
        let mut scalar: f32 = 0.0;
        let get_scalar = self.volume.vtbl().get_master_volume_level_scalar;
        // SAFETY: self.volume 为有效 IAudioEndpointVolume，scalar 为可写输出指针。
        let hr = unsafe { get_scalar(self.volume.as_ptr(), &mut scalar) };
        check_hr("IAudioEndpointVolume::GetMasterVolumeLevelScalar", hr)?;

        let mut muted: BOOL = 0;
        let get_mute = self.volume.vtbl().get_mute;
        // SAFETY: self.volume 为有效 IAudioEndpointVolume，muted 为可写输出指针。
        let hr = unsafe { get_mute(self.volume.as_ptr(), &mut muted) };
        check_hr("IAudioEndpointVolume::GetMute", hr)?;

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
        check_hr("IAudioEndpointVolume::SetMasterVolumeLevelScalar", hr)
    }

    fn set_muted(&self, muted: bool) -> Result<(), PlatformError> {
        let set_mute = self.volume.vtbl().set_mute;
        // SAFETY: self.volume 为有效 IAudioEndpointVolume，事件上下文可为 null。
        let hr = unsafe { set_mute(self.volume.as_ptr(), i32::from(muted), ptr::null()) };
        check_hr("IAudioEndpointVolume::SetMute", hr)
    }
}

fn check_hr(what: &str, hr: HRESULT) -> Result<(), PlatformError> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(hr_err(what, hr))
    }
}

fn hr_err(what: &str, hr: HRESULT) -> PlatformError {
    PlatformError::Failed(format!("音量控制失败（{what}: 0x{:08X}）", hr as u32))
}

pub(crate) fn system_volume() -> Option<AudioVolume> {
    EndpointVolume::open().ok()?.read().ok()
}

pub(crate) fn set_system_volume(
    percent: Option<u8>,
    muted: Option<bool>,
) -> Result<AudioVolume, PlatformError> {
    let endpoint = EndpointVolume::open()?;
    if let Some(p) = percent {
        endpoint.set_percent(p)?;
    }
    if let Some(m) = muted {
        endpoint.set_muted(m)?;
    }
    endpoint.read()
}
