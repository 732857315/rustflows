//! DXGI 1.2 Desktop Duplication 屏幕采集。
//!
//! 通过动态加载 `d3d11.dll`（`D3D11CreateDevice`）与极简 `#[repr(C)]` COM 虚表实现低开销
//! GPU 桌面复制，无需引入 `windows-sys` 的 Direct3D/DXGI feature：
//! - 静止画面时 `AcquireNextFrame` 返回 `DXGI_ERROR_WAIT_TIMEOUT`，不复制也不产出新帧；
//! - 仅光标移动（`LastPresentTime == 0`）时复用最近一次无光标底帧，由调用方叠加最新光标；
//! - `ReleaseFrame` 与 `Unmap` 均由 RAII 守卫管理，异常路径绝不泄漏桌面帧或映射。

use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr;
use std::sync::OnceLock;

use rf_platform_api::PlatformError;
use windows_sys::Win32::Foundation::{HMODULE, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::HMONITOR;
use windows_sys::core::{BOOL, GUID, HRESULT, IUnknown_Vtbl};

use crate::LoadedModule;
use crate::audio::ComPtr;
use crate::convert::output_size;
use crate::layout::Monitor;

/// `IID_IDXGIFactory1` (`770aae78-f26f-4dba-a829-253c83d1b387`)。
const IID_IDXGI_FACTORY1: GUID = GUID::from_u128(0x770aae78_f26f_4dba_a829_253c83d1b387);
/// `IID_IDXGIDevice` (`54ec77fa-1377-44e6-8c32-88fd5f44c84c`)。
const IID_IDXGI_DEVICE: GUID = GUID::from_u128(0x54ec77fa_1377_44e6_8c32_88fd5f44c84c);
/// `IID_IDXGIOutput1` (`00cddea8-939b-4b83-a340-a685226666cc`)。
const IID_IDXGI_OUTPUT1: GUID = GUID::from_u128(0x00cddea8_939b_4b83_a340_a685226666cc);
/// `IID_ID3D11Texture2D` (`6f15aaf2-d208-4e89-9ab4-489535d34f9c`)。
const IID_ID3D11_TEXTURE2D: GUID = GUID::from_u128(0x6f15aaf2_d208_4e89_9ab4_489535d34f9c);

const D3D_DRIVER_TYPE_UNKNOWN: i32 = 0;
const D3D_DRIVER_TYPE_HARDWARE: i32 = 1;
const D3D11_CREATE_DEVICE_BGRA_SUPPORT: u32 = 0x20;
const D3D11_SDK_VERSION: u32 = 7;
const D3D_FEATURE_LEVELS: [i32; 4] = [0xb100, 0xb000, 0xa100, 0xa000];

const DXGI_FORMAT_B8G8R8A8_UNORM: i32 = 87;
const DXGI_MODE_ROTATION_IDENTITY: i32 = 1;
const D3D11_USAGE_STAGING: i32 = 3;
const D3D11_CPU_ACCESS_READ: u32 = 0x0002_0000;
const D3D11_MAP_READ: i32 = 1;

const DXGI_ERROR_NOT_FOUND: HRESULT = 0x887A_0002_u32 as HRESULT;
const DXGI_ERROR_UNSUPPORTED: HRESULT = 0x887A_0004_u32 as HRESULT;
const DXGI_ERROR_WAIT_TIMEOUT: HRESULT = 0x887A_0027_u32 as HRESULT;

type D3d11CreateDeviceFn = unsafe extern "system" fn(
    adapter: *mut c_void,
    driver_type: i32,
    software: HMODULE,
    flags: u32,
    feature_levels: *const i32,
    feature_level_count: u32,
    sdk_version: u32,
    device: *mut *mut c_void,
    feature_level: *mut i32,
    immediate_context: *mut *mut c_void,
) -> HRESULT;

type CreateDxgiFactory1Fn =
    unsafe extern "system" fn(riid: *const GUID, factory: *mut *mut c_void) -> HRESULT;

fn load_create_dxgi_factory1() -> Option<CreateDxgiFactory1Fn> {
    static FN: OnceLock<Option<CreateDxgiFactory1Fn>> = OnceLock::new();
    *FN.get_or_init(|| {
        let module = LoadedModule::load("dxgi.dll").ok()?;
        // SAFETY: `CreateDXGIFactory1` 导出签名与 `CreateDxgiFactory1Fn` 一致。
        let func: CreateDxgiFactory1Fn = unsafe { module.get_symbol(c"CreateDXGIFactory1") }.ok()?;
        // 保持 dxgi.dll 常驻进程，使缓存的函数指针在 `'static` 生命周期内始终有效。
        module.leak();
        Some(func)
    })
}

fn load_d3d11_create_device() -> Result<D3d11CreateDeviceFn, PlatformError> {
    static FN: OnceLock<Result<D3d11CreateDeviceFn, String>> = OnceLock::new();
    match FN.get_or_init(|| {
        let module = LoadedModule::load("d3d11.dll")?;
        // SAFETY: `D3D11CreateDevice` 导出签名与 `D3d11CreateDeviceFn` 一致。
        let func: D3d11CreateDeviceFn = unsafe { module.get_symbol(c"D3D11CreateDevice") }?;
        // 保持系统 DLL 常驻进程，使缓存的函数指针在 `'static` 生命周期内始终有效。
        module.leak();
        Ok(func)
    }) {
        Ok(f) => Ok(*f),
        Err(e) => Err(PlatformError::Failed(e.clone())),
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DxgiSampleDesc {
    count: u32,
    quality: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct D3d11Texture2dDesc {
    width: u32,
    height: u32,
    mip_levels: u32,
    array_size: u32,
    format: i32,
    sample_desc: DxgiSampleDesc,
    usage: i32,
    bind_flags: u32,
    cpu_access_flags: u32,
    misc_flags: u32,
}

#[repr(C)]
struct D3d11MappedSubresource {
    data: *mut c_void,
    row_pitch: u32,
    depth_pitch: u32,
}

#[repr(C)]
struct DxgiOutputDesc {
    device_name: [u16; 32],
    desktop_coordinates: RECT,
    attached_to_desktop: BOOL,
    rotation: i32,
    monitor: HMONITOR,
}

#[repr(C)]
#[derive(Default)]
struct DxgiOutduplPointerPosition {
    position: POINT,
    visible: BOOL,
}

#[repr(C)]
#[derive(Default)]
struct DxgiOutduplFrameInfo {
    last_present_time: i64,
    last_mouse_update_time: i64,
    accumulated_frames: u32,
    rects_coalesced: BOOL,
    protected_content_masked_out: BOOL,
    pointer_position: DxgiOutduplPointerPosition,
    total_metadata_buffer_size: u32,
    pointer_shape_buffer_size: u32,
}

/// `ID3D11Device` 虚表（`d3d11.h`），槽位 0..=5。
#[repr(C)]
struct ID3D11DeviceVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=4: CreateBuffer, CreateTexture1D
    _pad_03_04: [*const c_void; 2],
    // 槽位 5: CreateTexture2D
    create_texture2d: unsafe extern "system" fn(
        this: *mut c_void,
        desc: *const D3d11Texture2dDesc,
        initial_data: *const c_void,
        texture2d: *mut *mut c_void,
    ) -> HRESULT,
}

/// `ID3D11DeviceContext` 虚表（`d3d11.h`），槽位 0..=47。
#[repr(C)]
struct ID3D11DeviceContextVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=6: ID3D11DeviceChild (GetDevice, GetPrivateData, SetPrivateData, SetPrivateDataInterface)
    _pad_child: [*const c_void; 4],
    // 槽位 7..=13: VSSetConstantBuffers .. Draw
    _pad_07_13: [*const c_void; 7],
    // 槽位 14: Map
    map: unsafe extern "system" fn(
        this: *mut c_void,
        resource: *mut c_void,
        subresource: u32,
        map_type: i32,
        map_flags: u32,
        mapped_resource: *mut D3d11MappedSubresource,
    ) -> HRESULT,
    // 槽位 15: Unmap
    unmap: unsafe extern "system" fn(this: *mut c_void, resource: *mut c_void, subresource: u32),
    // 槽位 16..=46: PSSetConstantBuffers .. CopySubresourceRegion
    _pad_16_46: [*const c_void; 31],
    // 槽位 47: CopyResource
    copy_resource: unsafe extern "system" fn(
        this: *mut c_void,
        dst_resource: *mut c_void,
        src_resource: *mut c_void,
    ),
}

/// `ID3D11Texture2D` 虚表（`d3d11.h`），槽位 0..=10。
#[repr(C)]
struct ID3D11Texture2DVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=6: ID3D11DeviceChild
    _pad_child: [*const c_void; 4],
    // 槽位 7..=9: ID3D11Resource (GetType, SetEvictionPriority, GetEvictionPriority)
    _pad_res: [*const c_void; 3],
    // 槽位 10: GetDesc
    get_desc: unsafe extern "system" fn(this: *mut c_void, desc: *mut D3d11Texture2dDesc),
}

/// `IDXGIFactory1` 虚表（`dxgi.h`），槽位 0..=12。
#[repr(C)]
struct IDXGIFactory1Vtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=6: IDXGIObject
    _pad_obj: [*const c_void; 4],
    // 槽位 7..=11: IDXGIFactory (EnumAdapters, MakeWindowAssociation, GetWindowAssociation, CreateSwapChain, CreateSoftwareAdapter)
    _pad_factory: [*const c_void; 5],
    // 槽位 12: EnumAdapters1
    enum_adapters1: unsafe extern "system" fn(
        this: *mut c_void,
        adapter_index: u32,
        adapter: *mut *mut c_void,
    ) -> HRESULT,
}

/// `IDXGIDevice` 虚表（`dxgi.h`），槽位 0..=7。
#[repr(C)]
struct IDXGIDeviceVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=6: IDXGIObject
    _pad_obj: [*const c_void; 4],
    // 槽位 7: GetAdapter
    get_adapter:
        unsafe extern "system" fn(this: *mut c_void, adapter: *mut *mut c_void) -> HRESULT,
}

/// `IDXGIAdapter` 虚表（`dxgi.h`），槽位 0..=7。
#[repr(C)]
struct IDXGIAdapterVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=6: IDXGIObject
    _pad_obj: [*const c_void; 4],
    // 槽位 7: EnumOutputs
    enum_outputs: unsafe extern "system" fn(
        this: *mut c_void,
        output_index: u32,
        output: *mut *mut c_void,
    ) -> HRESULT,
}

/// `IDXGIOutput` 虚表（`dxgi.h`），槽位 0..=7。
#[repr(C)]
struct IDXGIOutputVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=6: IDXGIObject
    _pad_obj: [*const c_void; 4],
    // 槽位 7: GetDesc
    get_desc:
        unsafe extern "system" fn(this: *mut c_void, desc: *mut DxgiOutputDesc) -> HRESULT,
}

/// `IDXGIOutput1` 虚表（`dxgi1_2.h`），槽位 0..=22。
#[repr(C)]
struct IDXGIOutput1Vtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=6: IDXGIObject
    _pad_obj: [*const c_void; 4],
    // 槽位 7..=18: IDXGIOutput (12 methods)
    _pad_output: [*const c_void; 12],
    // 槽位 19..=21: GetDisplayModeList1, FindClosestMatchingMode1, GetDisplaySurfaceData1
    _pad_19_21: [*const c_void; 3],
    // 槽位 22: DuplicateOutput
    duplicate_output: unsafe extern "system" fn(
        this: *mut c_void,
        device: *mut c_void,
        output_duplication: *mut *mut c_void,
    ) -> HRESULT,
}

/// `IDXGIOutputDuplication` 虚表（`dxgi1_2.h`），槽位 0..=14。
#[repr(C)]
struct IDXGIOutputDuplicationVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=6: IDXGIObject
    _pad_obj: [*const c_void; 4],
    // 槽位 7: GetDesc
    _get_desc: *const c_void,
    // 槽位 8: AcquireNextFrame
    acquire_next_frame: unsafe extern "system" fn(
        this: *mut c_void,
        timeout_ms: u32,
        frame_info: *mut DxgiOutduplFrameInfo,
        desktop_resource: *mut *mut c_void,
    ) -> HRESULT,
    // 槽位 9..=13: GetFrameDirtyRects .. UnMapDesktopSurface
    _pad_09_13: [*const c_void; 5],
    // 槽位 14: ReleaseFrame
    release_frame: unsafe extern "system" fn(this: *mut c_void) -> HRESULT,
}

const _: () = {
    const PTR: usize = size_of::<*const c_void>();
    assert!(offset_of!(ID3D11DeviceVtbl, create_texture2d) == 5 * PTR);
    assert!(offset_of!(ID3D11DeviceContextVtbl, map) == 14 * PTR);
    assert!(offset_of!(ID3D11DeviceContextVtbl, unmap) == 15 * PTR);
    assert!(offset_of!(ID3D11DeviceContextVtbl, copy_resource) == 47 * PTR);
    assert!(offset_of!(ID3D11Texture2DVtbl, get_desc) == 10 * PTR);
    assert!(offset_of!(IDXGIFactory1Vtbl, enum_adapters1) == 12 * PTR);
    assert!(offset_of!(IDXGIDeviceVtbl, get_adapter) == 7 * PTR);
    assert!(offset_of!(IDXGIAdapterVtbl, enum_outputs) == 7 * PTR);
    assert!(offset_of!(IDXGIOutputVtbl, get_desc) == 7 * PTR);
    assert!(offset_of!(IDXGIOutput1Vtbl, duplicate_output) == 22 * PTR);
    assert!(offset_of!(IDXGIOutputDuplicationVtbl, acquire_next_frame) == 8 * PTR);
    assert!(offset_of!(IDXGIOutputDuplicationVtbl, release_frame) == 14 * PTR);
};

struct FrameGuard<'a> {
    dup: &'a ComPtr<IDXGIOutputDuplicationVtbl>,
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        let release_frame = self.dup.vtbl().release_frame;
        // SAFETY: 与对应 `AcquireNextFrame` 成功调用配对释放桌面帧。
        let _ = unsafe { release_frame(self.dup.as_ptr()) };
    }
}

struct MapGuard<'a> {
    ctx: &'a ComPtr<ID3D11DeviceContextVtbl>,
    resource: &'a ComPtr<ID3D11Texture2DVtbl>,
}

impl Drop for MapGuard<'_> {
    fn drop(&mut self) {
        let unmap = self.ctx.vtbl().unmap;
        // SAFETY: 与对应 `ID3D11DeviceContext::Map` 成功调用配对解除映射。
        unsafe { unmap(self.ctx.as_ptr(), self.resource.as_ptr(), 0) };
    }
}

/// 单次 `AcquireNextFrame` 的结果。
pub(crate) enum AcquireStatus {
    /// 已将最新无光标 BGRA 帧写入调用方缓冲区。
    Frame,
    /// 超时期间桌面与光标均无更新，可跳过产出新帧。
    Timeout,
    /// 复制会话失效或格式不再匹配（调用方应释放并回退 GDI）。
    Lost,
}

/// DXGI 1.2 桌面复制采集器。字段按声明顺序释放（`dup` / `staging` 先于 `ctx` / `device`）。
pub(crate) struct DxgiGrabber {
    dup: ComPtr<IDXGIOutputDuplicationVtbl>,
    staging: ComPtr<ID3D11Texture2DVtbl>,
    ctx: ComPtr<ID3D11DeviceContextVtbl>,
    _device: ComPtr<ID3D11DeviceVtbl>,
    src_w: u32,
    src_h: u32,
    out_w: i32,
    out_h: i32,
    base_frame: Vec<u8>,
    has_base: bool,
}

impl DxgiGrabber {
    pub(crate) fn new(source: Monitor, max_width: u32) -> Result<Self, PlatformError> {
        if source.width <= 0 || source.height <= 0 {
            return Err(PlatformError::Failed("无效的显示器尺寸".to_owned()));
        }
        let create_device = load_d3d11_create_device()?;
        let (device, ctx, output) = create_device_and_output(create_device, source)?;
        // SAFETY: `IDXGIOutput1Vtbl` 与 `IID_IDXGI_OUTPUT1` 精确匹配。
        let output1: ComPtr<IDXGIOutput1Vtbl> = unsafe { output.query_interface(&IID_IDXGI_OUTPUT1) }
            .map_err(|hr| hr_err("QueryInterface(IDXGIOutput1)", hr))?;

        let mut dup_raw: *mut c_void = ptr::null_mut();
        let duplicate = output1.vtbl().duplicate_output;
        // SAFETY: `output1` 与 `device` 均有效，`dup_raw` 为可写输出指针。
        let hr = unsafe { duplicate(output1.as_ptr(), device.as_ptr(), &mut dup_raw) };
        check_hr("IDXGIOutput1::DuplicateOutput", hr)?;
        // SAFETY: `DuplicateOutput` 成功返回带引用计数的 `IDXGIOutputDuplication` 指针。
        let dup: ComPtr<IDXGIOutputDuplicationVtbl> = unsafe { ComPtr::from_raw(dup_raw) }
            .ok_or_else(|| PlatformError::Failed("IDXGIOutputDuplication 返回空指针".to_owned()))?;

        let src_w = source.width as u32;
        let src_h = source.height as u32;
        let staging = create_staging_texture(&device, src_w, src_h)?;
        let (out_w, out_h) = output_size(source.width, source.height, max_width);
        let base_len = out_w as usize * out_h as usize * 4;

        Ok(Self {
            dup,
            staging,
            ctx,
            _device: device,
            src_w,
            src_h,
            out_w,
            out_h,
            base_frame: vec![0u8; base_len],
            has_base: false,
        })
    }

    pub(crate) fn width(&self) -> i32 {
        self.out_w
    }

    pub(crate) fn height(&self) -> i32 {
        self.out_h
    }

    pub(crate) fn has_base(&self) -> bool {
        self.has_base
    }

    /// 获取下一帧并写入 `out_buf`（紧凑 BGRA，`alpha = 0xFF`，不含硬件光标）。
    pub(crate) fn acquire(&mut self, timeout_ms: u32, out_buf: &mut Vec<u8>) -> AcquireStatus {
        let mut info = DxgiOutduplFrameInfo::default();
        let mut res_raw: *mut c_void = ptr::null_mut();
        let acquire = self.dup.vtbl().acquire_next_frame;
        // SAFETY: `self.dup` 有效，`info` 与 `res_raw` 为可写输出指针。
        let hr = unsafe { acquire(self.dup.as_ptr(), timeout_ms, &mut info, &mut res_raw) };
        if hr == DXGI_ERROR_WAIT_TIMEOUT {
            return AcquireStatus::Timeout;
        }
        if hr < 0 {
            return AcquireStatus::Lost;
        }
        // 确保在所有返回路径上先释放桌面纹理引用，再调用 `ReleaseFrame`。
        let _frame_guard = FrameGuard { dup: &self.dup };
        // SAFETY: `AcquireNextFrame` 成功返回带引用计数的 `IDXGIResource`（继承自 `IUnknown`）。
        let Some(desktop_res) = (unsafe { ComPtr::<IUnknown_Vtbl>::from_raw(res_raw) }) else {
            return AcquireStatus::Lost;
        };

        // `protected_content_masked_out` 为真时仍保留已呈现帧，不主动报错回退。
        let desktop_changed = info.last_present_time != 0 || info.accumulated_frames != 0;
        if !desktop_changed && !self.has_base {
            // 首次 `AcquireNextFrame` 若仅为光标/元数据事件，桌面纹理尚未呈现（全零黑屏），必须跳过。
            drop(desktop_res);
            return AcquireStatus::Timeout;
        }
        if desktop_changed {
            // SAFETY: `ID3D11Texture2DVtbl` 与 `IID_ID3D11_TEXTURE2D` 精确匹配。
            let Ok(desktop_tex) =
                (unsafe { desktop_res.query_interface::<ID3D11Texture2DVtbl>(&IID_ID3D11_TEXTURE2D) })
            else {
                return AcquireStatus::Lost;
            };
            let mut desc = D3d11Texture2dDesc {
                width: 0,
                height: 0,
                mip_levels: 0,
                array_size: 0,
                format: 0,
                sample_desc: DxgiSampleDesc {
                    count: 1,
                    quality: 0,
                },
                usage: 0,
                bind_flags: 0,
                cpu_access_flags: 0,
                misc_flags: 0,
            };
            let get_desc = desktop_tex.vtbl().get_desc;
            // SAFETY: `desktop_tex` 有效，`desc` 为可写输出指针。
            unsafe { get_desc(desktop_tex.as_ptr(), &mut desc) };
            if desc.width != self.src_w
                || desc.height != self.src_h
                || desc.format != DXGI_FORMAT_B8G8R8A8_UNORM
            {
                return AcquireStatus::Lost;
            }

            let copy_resource = self.ctx.vtbl().copy_resource;
            // SAFETY: `staging` 与 `desktop_tex` 同属本设备且尺寸/格式完全一致。
            unsafe {
                copy_resource(
                    self.ctx.as_ptr(),
                    self.staging.as_ptr(),
                    desktop_tex.as_ptr(),
                )
            };
            drop(desktop_tex);
            drop(desktop_res);

            let mut mapped = D3d11MappedSubresource {
                data: ptr::null_mut(),
                row_pitch: 0,
                depth_pitch: 0,
            };
            let map = self.ctx.vtbl().map;
            // SAFETY: `staging` 为 `D3D11_USAGE_STAGING` + `CPU_ACCESS_READ` 纹理，`mapped` 可写。
            let hr = unsafe {
                map(
                    self.ctx.as_ptr(),
                    self.staging.as_ptr(),
                    0,
                    D3D11_MAP_READ,
                    0,
                    &mut mapped,
                )
            };
            if hr < 0 {
                return AcquireStatus::Lost;
            }
            let _map_guard = MapGuard {
                ctx: &self.ctx,
                resource: &self.staging,
            };
            if mapped.data.is_null() {
                return AcquireStatus::Lost;
            }
            let row_pitch = mapped.row_pitch as usize;
            let src_w = self.src_w as usize;
            let src_h = self.src_h as usize;
            let min_row = src_w * 4;
            if row_pitch < min_row {
                return AcquireStatus::Lost;
            }
            let total_bytes = (src_h - 1) * row_pitch + min_row;
            // SAFETY: `Map` 保证在 `Unmap` 前 `mapped.data` 按 `row_pitch` 包含全部 `src_h` 行可读像素。
            let src = unsafe { std::slice::from_raw_parts(mapped.data.cast::<u8>(), total_bytes) };
            copy_or_downscale_bgra(
                src,
                row_pitch,
                src_w,
                src_h,
                &mut self.base_frame,
                self.out_w as usize,
                self.out_h as usize,
            );
            self.has_base = true;
        } else {
            drop(desktop_res);
        }

        out_buf.resize(self.base_frame.len(), 0);
        out_buf.copy_from_slice(&self.base_frame);
        AcquireStatus::Frame
    }
}

type DeviceAndOutput = (
    ComPtr<ID3D11DeviceVtbl>,
    ComPtr<ID3D11DeviceContextVtbl>,
    ComPtr<IDXGIOutputVtbl>,
);

fn create_device_and_output(
    create_device: D3d11CreateDeviceFn,
    source: Monitor,
) -> Result<DeviceAndOutput, PlatformError> {
    // 优先经 `CreateDXGIFactory1` 枚举全部显卡适配器（兼容核显 + 独显混合本与多 GPU / IDD）。
    if let Some(create_factory) = load_create_dxgi_factory1() {
        let mut factory_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `IID_IDXGI_FACTORY1` 有效，`factory_raw` 为可写输出指针。
        let hr = unsafe { create_factory(&IID_IDXGI_FACTORY1, &mut factory_raw) };
        if hr >= 0
            // SAFETY: `CreateDXGIFactory1` 成功返回带引用计数的 `IDXGIFactory1` 指针。
            && let Some(factory) = unsafe { ComPtr::<IDXGIFactory1Vtbl>::from_raw(factory_raw) }
        {
            let enum_adapters = factory.vtbl().enum_adapters1;
            for index in 0..32u32 {
                let mut adapter_raw: *mut c_void = ptr::null_mut();
                // SAFETY: `factory` 有效，`adapter_raw` 为可写输出指针。
                let ahr = unsafe { enum_adapters(factory.as_ptr(), index, &mut adapter_raw) };
                if ahr == DXGI_ERROR_NOT_FOUND {
                    break;
                }
                if ahr < 0 {
                    continue;
                }
                // SAFETY: `IDXGIAdapter1` 继承自 `IDXGIAdapter`，首 8 个虚表槽位完全兼容。
                let Some(adapter) = (unsafe { ComPtr::<IDXGIAdapterVtbl>::from_raw(adapter_raw) })
                else {
                    continue;
                };
                match find_matching_output(&adapter, source) {
                    OutputMatch::Found(output) => {
                        let (device, ctx) = create_d3d11_device(
                            create_device,
                            adapter.as_ptr(),
                            D3D_DRIVER_TYPE_UNKNOWN,
                        )?;
                        return Ok((device, ctx, output));
                    }
                    OutputMatch::Unsupported(err) => return Err(err),
                    OutputMatch::NotFound => {}
                }
            }
            return Err(PlatformError::Failed("未找到匹配的 DXGI 显示器输出".to_owned()));
        }
    }

    // `dxgi.dll` 加载或工厂创建失败时回退到默认硬件适配器。
    let (device, ctx) =
        create_d3d11_device(create_device, ptr::null_mut(), D3D_DRIVER_TYPE_HARDWARE)?;
    // SAFETY: `IDXGIDeviceVtbl` 与 `IID_IDXGI_DEVICE` 精确匹配。
    let dxgi_device: ComPtr<IDXGIDeviceVtbl> = unsafe { device.query_interface(&IID_IDXGI_DEVICE) }
        .map_err(|hr| hr_err("QueryInterface(IDXGIDevice)", hr))?;

    let mut adapter_raw: *mut c_void = ptr::null_mut();
    let get_adapter = dxgi_device.vtbl().get_adapter;
    // SAFETY: `dxgi_device` 有效，`adapter_raw` 为可写输出指针。
    let hr = unsafe { get_adapter(dxgi_device.as_ptr(), &mut adapter_raw) };
    check_hr("IDXGIDevice::GetAdapter", hr)?;
    // SAFETY: `GetAdapter` 成功返回带引用计数的 `IDXGIAdapter` 指针。
    let adapter: ComPtr<IDXGIAdapterVtbl> = unsafe { ComPtr::from_raw(adapter_raw) }
        .ok_or_else(|| PlatformError::Failed("IDXGIAdapter 返回空指针".to_owned()))?;

    match find_matching_output(&adapter, source) {
        OutputMatch::Found(output) => Ok((device, ctx, output)),
        OutputMatch::Unsupported(err) => Err(err),
        OutputMatch::NotFound => {
            Err(PlatformError::Failed("未找到匹配的 DXGI 显示器输出".to_owned()))
        }
    }
}

fn create_d3d11_device(
    create_device: D3d11CreateDeviceFn,
    adapter: *mut c_void,
    driver_type: i32,
) -> Result<(ComPtr<ID3D11DeviceVtbl>, ComPtr<ID3D11DeviceContextVtbl>), PlatformError> {
    let mut device_raw: *mut c_void = ptr::null_mut();
    let mut ctx_raw: *mut c_void = ptr::null_mut();
    let mut feature_level: i32 = 0;
    // SAFETY: `adapter` 为空或有效 `IDXGIAdapter`（对应 `D3D_DRIVER_TYPE_UNKNOWN`），输出指针均可写。
    let hr = unsafe {
        create_device(
            adapter,
            driver_type,
            ptr::null_mut(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D_FEATURE_LEVELS.as_ptr(),
            D3D_FEATURE_LEVELS.len() as u32,
            D3D11_SDK_VERSION,
            &mut device_raw,
            &mut feature_level,
            &mut ctx_raw,
        )
    };
    check_hr("D3D11CreateDevice", hr)?;
    // SAFETY: `D3D11CreateDevice` 成功返回带引用计数的 `ID3D11Device`。
    let device = unsafe { ComPtr::<ID3D11DeviceVtbl>::from_raw(device_raw) }
        .ok_or_else(|| PlatformError::Failed("ID3D11Device 返回空指针".to_owned()))?;
    // SAFETY: `D3D11CreateDevice` 成功返回带引用计数的 `ID3D11DeviceContext`。
    let ctx = unsafe { ComPtr::<ID3D11DeviceContextVtbl>::from_raw(ctx_raw) }
        .ok_or_else(|| PlatformError::Failed("ID3D11DeviceContext 返回空指针".to_owned()))?;
    Ok((device, ctx))
}

enum OutputMatch {
    Found(ComPtr<IDXGIOutputVtbl>),
    NotFound,
    Unsupported(PlatformError),
}

fn find_matching_output(adapter: &ComPtr<IDXGIAdapterVtbl>, source: Monitor) -> OutputMatch {
    let enum_outputs = adapter.vtbl().enum_outputs;
    for index in 0..32u32 {
        let mut out_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `adapter` 有效，`out_raw` 为可写输出指针。
        let hr = unsafe { enum_outputs(adapter.as_ptr(), index, &mut out_raw) };
        if hr == DXGI_ERROR_NOT_FOUND {
            break;
        }
        if hr < 0 {
            continue;
        }
        // SAFETY: `EnumOutputs` 成功返回带引用计数的 `IDXGIOutput`。
        let Some(output) = (unsafe { ComPtr::<IDXGIOutputVtbl>::from_raw(out_raw) }) else {
            continue;
        };
        let mut desc = DxgiOutputDesc {
            device_name: [0; 32],
            desktop_coordinates: RECT::default(),
            attached_to_desktop: 0,
            rotation: 0,
            monitor: ptr::null_mut(),
        };
        let get_desc = output.vtbl().get_desc;
        // SAFETY: `output` 有效，`desc` 为可写输出指针。
        if unsafe { get_desc(output.as_ptr(), &mut desc) } < 0 {
            continue;
        }
        let r = desc.desktop_coordinates;
        if desc.attached_to_desktop != 0
            && r.left == source.x
            && r.top == source.y
            && (r.right - r.left) == source.width
            && (r.bottom - r.top) == source.height
        {
            if desc.rotation > DXGI_MODE_ROTATION_IDENTITY {
                return OutputMatch::Unsupported(hr_err(
                    "不支持旋转显示器的 DXGI 直接复制",
                    DXGI_ERROR_UNSUPPORTED,
                ));
            }
            return OutputMatch::Found(output);
        }
    }
    OutputMatch::NotFound
}

fn create_staging_texture(
    device: &ComPtr<ID3D11DeviceVtbl>,
    width: u32,
    height: u32,
) -> Result<ComPtr<ID3D11Texture2DVtbl>, PlatformError> {
    let desc = D3d11Texture2dDesc {
        width,
        height,
        mip_levels: 1,
        array_size: 1,
        format: DXGI_FORMAT_B8G8R8A8_UNORM,
        sample_desc: DxgiSampleDesc {
            count: 1,
            quality: 0,
        },
        usage: D3D11_USAGE_STAGING,
        bind_flags: 0,
        cpu_access_flags: D3D11_CPU_ACCESS_READ,
        misc_flags: 0,
    };
    let mut raw: *mut c_void = ptr::null_mut();
    let create_tex = device.vtbl().create_texture2d;
    // SAFETY: `device` 有效，`desc` 为有效纹理描述，初始数据为 null，`raw` 可写。
    let hr = unsafe { create_tex(device.as_ptr(), &desc, ptr::null(), &mut raw) };
    check_hr("ID3D11Device::CreateTexture2D", hr)?;
    // SAFETY: `CreateTexture2D` 成功返回带引用计数的 `ID3D11Texture2D`。
    unsafe { ComPtr::from_raw(raw) }
        .ok_or_else(|| PlatformError::Failed("ID3D11Texture2D 返回空指针".to_owned()))
}

/// 将源 BGRA 缓冲按行复制或盒式均值缩放到目标紧凑 BGRA 缓冲，并强制 alpha = `0xFF`。
fn copy_or_downscale_bgra(
    src: &[u8],
    src_pitch: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
) {
    if src_w == dst_w && src_h == dst_h {
        let row_bytes = dst_w * 4;
        for y in 0..dst_h {
            let s_row = &src[y * src_pitch..y * src_pitch + row_bytes];
            let d_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
            for (d_px, s_px) in d_row.chunks_exact_mut(4).zip(s_row.chunks_exact(4)) {
                d_px[0] = s_px[0];
                d_px[1] = s_px[1];
                d_px[2] = s_px[2];
                d_px[3] = 0xFF;
            }
        }
        return;
    }

    for dy in 0..dst_h {
        let sy0 = dy * src_h / dst_h;
        let sy1 = ((dy + 1) * src_h / dst_h).max(sy0 + 1).min(src_h);
        let d_row = &mut dst[dy * dst_w * 4..(dy + 1) * dst_w * 4];
        for (dx, d_px) in d_row.chunks_exact_mut(4).enumerate() {
            let sx0 = dx * src_w / dst_w;
            let sx1 = ((dx + 1) * src_w / dst_w).max(sx0 + 1).min(src_w);
            let count = (sy1 - sy0) * (sx1 - sx0);
            if count == 1 {
                let off = sy0 * src_pitch + sx0 * 4;
                d_px[0] = src[off];
                d_px[1] = src[off + 1];
                d_px[2] = src[off + 2];
                d_px[3] = 0xFF;
                continue;
            }
            let (mut b, mut g, mut r) = (0u64, 0u64, 0u64);
            for sy in sy0..sy1 {
                let row = sy * src_pitch;
                for sx in sx0..sx1 {
                    let off = row + sx * 4;
                    b += u64::from(src[off]);
                    g += u64::from(src[off + 1]);
                    r += u64::from(src[off + 2]);
                }
            }
            let cnt = count as u64;
            let half = cnt / 2;
            d_px[0] = ((b + half) / cnt) as u8;
            d_px[1] = ((g + half) / cnt) as u8;
            d_px[2] = ((r + half) / cnt) as u8;
            d_px[3] = 0xFF;
        }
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
    PlatformError::Failed(format!("DXGI 采集失败（{what}: 0x{:08X}）", hr as u32))
}
