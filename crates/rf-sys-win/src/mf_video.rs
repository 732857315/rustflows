//! Windows Media Foundation H.264 编解码（`CLSID_CMSH264EncoderMFT` / `CLSID_CMSH264DecoderMFT`）。
//!
//! 通过动态加载 `mfplat.dll` 与极简 `#[repr(C)]` COM 虚表调用系统内置同步 MFT，
//! 不引入额外 `windows-sys` feature 或 C 依赖。
//!
//! 为了严格遵守 COM 线程单元归属（`CoInitializeEx` 与 `CoUninitialize` 必须在同一线程配对，
//! 且调用方可能位于 STA UI 线程或跨线程移动 `Box<dyn VideoEncoder>` / `Box<dyn VideoDecoder>`），
//! 每个编码器与解码器实例都在各自独占的后台线程上创建并销毁 COM/MF 对象，外部无需任何
//! `unsafe impl Send`。

use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr;
use std::sync::{OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use rf_codec::color::{
    ColorRange, PackedFormat, YuvMatrix, YuvPlaneData, bgra_to_nv12, convert_yuv_to_rgb,
    nv12_to_bgra,
};
use rf_platform_api::{EncodedVideo, PlatformError, ScreenFrame, VideoDecoder, VideoEncoder};
use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_sys::core::{GUID, HRESULT, IUnknown_Vtbl};

const MF_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

fn join_bounded(handle: JoinHandle<()>, limit: std::time::Duration) {
    let deadline = std::time::Instant::now() + limit;
    while !handle.is_finished() {
        if std::time::Instant::now() >= deadline {
            return;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }
    let _ = handle.join();
}

use crate::LoadedModule;
use crate::audio::{ComGuard, ComPtr};

/// `CLSID_CMSH264EncoderMFT` (`6CA50344-051A-4DED-9779-A43305165E35`)。
const CLSID_CMSH264_ENCODER_MFT: GUID = GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);
/// `CLSID_CMSH264DecoderMFT` (`62CE7E72-4C71-4D20-B15D-452831A87D9D`)。
const CLSID_CMSH264_DECODER_MFT: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);
/// `IID_IMFTransform` (`BF94C121-5B05-4E6F-8000-BA598961414D`)。
const IID_IMF_TRANSFORM: GUID = GUID::from_u128(0xbf94c121_5b05_4e6f_8000_ba598961414d);
/// `IID_ICodecAPI` (`901DB4C7-31CE-41A2-85DC-8FA0BF41B8DA`)。
const IID_ICODEC_API: GUID = GUID::from_u128(0x901db4c7_31ce_41a2_85dc_8fa0bf41b8da);

const MF_MEDIA_TYPE_VIDEO: GUID = GUID::from_u128(0x73646976_0000_0010_8000_00aa00389b71);
const MF_VIDEO_FORMAT_H264: GUID = GUID::from_u128(0x34363248_0000_0010_8000_00aa00389b71);
const MF_VIDEO_FORMAT_NV12: GUID = GUID::from_u128(0x3231564e_0000_0010_8000_00aa00389b71);

const MF_MT_MAJOR_TYPE: GUID = GUID::from_u128(0x48eba18e_f8c9_4687_bf11_0a74c9f96a8f);
const MF_MT_SUBTYPE: GUID = GUID::from_u128(0xf7e34c9a_42e8_4714_b74b_cb29d72c35e5);
const MF_MT_AVG_BITRATE: GUID = GUID::from_u128(0x20332624_fb0d_4d9e_bd0d_cbf6786c102e);
const MF_MT_INTERLACE_MODE: GUID = GUID::from_u128(0xe2724bb8_e676_4806_b4b2_a8d6efb44ccd);
const MF_MT_FRAME_SIZE: GUID = GUID::from_u128(0x1652c33d_d6b2_4012_b834_72030849a37d);
const MF_MT_FRAME_RATE: GUID = GUID::from_u128(0xc459a2e8_3d2c_4e44_b132_fee5156c7bb0);
const MF_MT_DEFAULT_STRIDE: GUID = GUID::from_u128(0x644b4e48_1e02_4516_b0eb_c01ca9d49ac6);
const MF_MT_MPEG2_PROFILE: GUID = GUID::from_u128(0xad76a80b_2d5c_4e0b_b375_64e520137036);
const MF_MT_PIXEL_ASPECT_RATIO: GUID = GUID::from_u128(0xc6376a1e_8d0a_4027_be45_6d9a0ad39bb6);
const MF_MT_MINIMUM_DISPLAY_APERTURE: GUID = GUID::from_u128(0xd7388766_18fe_48c6_a177_ee894867c8c4);
const MF_MT_YUV_MATRIX: GUID = GUID::from_u128(0x3e23d450_2c75_4d25_a00e_b91670d12327);
const MF_MT_VIDEO_NOMINAL_RANGE: GUID = GUID::from_u128(0xc21b8ee5_b956_4071_8daf_325edf5cab11);
const MF_SAMPLE_EXTENSION_CLEAN_POINT: GUID =
    GUID::from_u128(0x9cdf01d8_a0f0_43ba_b077_eaa06cbd728a);
/// 与 `CODECAPI_AVLowLatencyMode` 共用同一 GUID。
const MF_LOW_LATENCY: GUID = GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

const CODECAPI_AV_LOW_LATENCY_MODE: GUID = MF_LOW_LATENCY;
const CODECAPI_AVENC_MPV_DEFAULT_B_PICTURE_COUNT: GUID =
    GUID::from_u128(0x8d390aac_dc5c_4200_b57f_814d04babab2);
const CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AVENC_VIDEO_FORCE_KEY_FRAME: GUID =
    GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);
const CODECAPI_AVENC_COMMON_MEAN_BIT_RATE: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);

const MF_VERSION: u32 = 0x0002_0070;
const MFSTARTUP_LITE: u32 = 1;

const MF_VIDEO_INTERLACE_PROGRESSIVE: u32 = 2;
const MF_VIDEO_TRANSFER_MATRIX_BT709: u32 = 1;
const MF_NOMINAL_RANGE_16_235: u32 = 2;
const E_AVENC_H264_VPROFILE_MAIN: u32 = 77;
const E_AVENC_COMMON_RATE_CONTROL_UNCONSTRAINED_VBR: u32 = 2;
const E_AVENC_COMMON_RATE_CONTROL_LOW_DELAY_VBR: u32 = 4;

const MFT_MESSAGE_NOTIFY_BEGIN_STREAMING: i32 = 0x1000_0000;
const MFT_MESSAGE_NOTIFY_START_OF_STREAM: i32 = 0x1000_0003;

const MFT_OUTPUT_STREAM_PROVIDES_SAMPLES: u32 = 0x100;
const MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES: u32 = 0x200;
const MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE: u32 = 0x100;
const MFT_OUTPUT_DATA_BUFFER_INCOMPLETE: u32 = 0x0100_0000;

const MF_E_NOTACCEPTING: HRESULT = 0xC00D_36B5_u32 as HRESULT;
const MF_E_NO_MORE_TYPES: HRESULT = 0xC00D_36B9_u32 as HRESULT;
const MF_E_TRANSFORM_STREAM_CHANGE: HRESULT = 0xC00D_6D61_u32 as HRESULT;
const MF_E_TRANSFORM_NEED_MORE_INPUT: HRESULT = 0xC00D_6D72_u32 as HRESULT;

const VT_BOOL: u16 = 11;
const VT_UI4: u16 = 19;
const VARIANT_TRUE: i16 = -1;
const VARIANT_FALSE: i16 = 0;

/// 最小码率下限（bit/s）。
const MIN_BITRATE: u32 = 100_000;
/// 解码器默认时间戳步长（约 60 fps，单位 100 ns）。
const DEFAULT_DECODE_DURATION_100NS: i64 = 166_667;

type MfStartupFn = unsafe extern "system" fn(version: u32, flags: u32) -> HRESULT;
type MfShutdownFn = unsafe extern "system" fn() -> HRESULT;
type MfCreateMediaTypeFn = unsafe extern "system" fn(media_type: *mut *mut c_void) -> HRESULT;
type MfCreateSampleFn = unsafe extern "system" fn(sample: *mut *mut c_void) -> HRESULT;
type MfCreateMemoryBufferFn =
    unsafe extern "system" fn(max_length: u32, buffer: *mut *mut c_void) -> HRESULT;

#[derive(Clone, Copy)]
struct MfApi {
    startup: MfStartupFn,
    shutdown: MfShutdownFn,
    create_media_type: MfCreateMediaTypeFn,
    create_sample: MfCreateSampleFn,
    create_memory_buffer: MfCreateMemoryBufferFn,
}

fn load_mf_api() -> Result<MfApi, PlatformError> {
    static API: OnceLock<Result<MfApi, String>> = OnceLock::new();
    match API.get_or_init(|| {
        let module = LoadedModule::load("mfplat.dll")?;
        // SAFETY: `MFStartup` 导出签名与 Windows SDK `mfapi.h` 声明一致。
        let startup = unsafe { module.get_symbol(c"MFStartup") }?;
        // SAFETY: `MFShutdown` 导出签名与 Windows SDK `mfapi.h` 声明一致。
        let shutdown = unsafe { module.get_symbol(c"MFShutdown") }?;
        // SAFETY: `MFCreateMediaType` 导出签名与 Windows SDK `mfapi.h` 声明一致。
        let create_media_type = unsafe { module.get_symbol(c"MFCreateMediaType") }?;
        // SAFETY: `MFCreateSample` 导出签名与 Windows SDK `mfapi.h` 声明一致。
        let create_sample = unsafe { module.get_symbol(c"MFCreateSample") }?;
        // SAFETY: `MFCreateMemoryBuffer` 导出签名与 Windows SDK `mfapi.h` 声明一致。
        let create_memory_buffer = unsafe { module.get_symbol(c"MFCreateMemoryBuffer") }?;
        // 保持 mfplat.dll 常驻进程，避免缓存函数指针失效及工作队列卸载竞态。
        module.leak();
        Ok(MfApi {
            startup,
            shutdown,
            create_media_type,
            create_sample,
            create_memory_buffer,
        })
    }) {
        Ok(api) => Ok(*api),
        Err(e) => Err(PlatformError::Failed(e.clone())),
    }
}

struct MfGuard {
    api: MfApi,
}

impl MfGuard {
    fn init() -> Result<Self, PlatformError> {
        let api = load_mf_api()?;
        // SAFETY: `MFStartup` 与 `Drop` 中的 `MFShutdown` 严格配对。
        let hr = unsafe { (api.startup)(MF_VERSION, MFSTARTUP_LITE) };
        check_hr("MFStartup", hr)?;
        Ok(Self { api })
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: 与 `MfGuard::init` 中成功的 `MFStartup` 配对调用。
        let _ = unsafe { (self.api.shutdown)() };
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
union VariantData {
    bool_val: i16,
    ul_val: u32,
    ll_val: i64,
    rec: [*mut c_void; 2],
}

/// 精简 `VARIANT`（`oaidl.h`），仅构造 `VT_BOOL` 与 `VT_UI4`（不含堆资源，无需 `VariantClear`）。
#[repr(C)]
struct Variant {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    data: VariantData,
}

impl Variant {
    fn from_bool(value: bool) -> Self {
        Self {
            vt: VT_BOOL,
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data: VariantData {
                bool_val: if value { VARIANT_TRUE } else { VARIANT_FALSE },
            },
        }
    }

    fn from_u32(value: u32) -> Self {
        Self {
            vt: VT_UI4,
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data: VariantData { ul_val: value },
        }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Variant>() == 24);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(size_of::<Variant>() == 16);

#[repr(C)]
#[derive(Default)]
struct MftOutputStreamInfo {
    dw_flags: u32,
    cb_size: u32,
    cb_alignment: u32,
}

#[repr(C)]
struct MftOutputDataBuffer {
    dw_stream_id: u32,
    p_sample: *mut c_void,
    dw_status: u32,
    p_events: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MfOffset {
    fract: u16,
    value: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MfVideoArea {
    offset_x: MfOffset,
    offset_y: MfOffset,
    width: i32,
    height: i32,
}

const _: () = assert!(size_of::<MfVideoArea>() == 16);

/// `IMFAttributes` 虚表（`mfobjects.h`），槽位 0..=32（共 33 项）。
#[repr(C)]
struct IMFAttributesVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=6: GetItem, GetItemType, CompareItem, Compare
    _pad_03_06: [*const c_void; 4],
    // 槽位 7: GetUINT32
    get_uint32: unsafe extern "system" fn(
        this: *mut c_void,
        key: *const GUID,
        value: *mut u32,
    ) -> HRESULT,
    // 槽位 8: GetUINT64
    get_uint64: unsafe extern "system" fn(
        this: *mut c_void,
        key: *const GUID,
        value: *mut u64,
    ) -> HRESULT,
    // 槽位 9: GetDouble
    _get_double: *const c_void,
    // 槽位 10: GetGUID
    get_guid: unsafe extern "system" fn(
        this: *mut c_void,
        key: *const GUID,
        value: *mut GUID,
    ) -> HRESULT,
    // 槽位 11..=14: GetStringLength, GetString, GetAllocatedString, GetBlobSize
    _pad_11_14: [*const c_void; 4],
    // 槽位 15: GetBlob
    get_blob: unsafe extern "system" fn(
        this: *mut c_void,
        key: *const GUID,
        buf: *mut u8,
        buf_size: u32,
        blob_size: *mut u32,
    ) -> HRESULT,
    // 槽位 16..=20: GetAllocatedBlob, GetUnknown, SetItem, DeleteItem, DeleteAllItems
    _pad_16_20: [*const c_void; 5],
    // 槽位 21: SetUINT32
    set_uint32:
        unsafe extern "system" fn(this: *mut c_void, key: *const GUID, value: u32) -> HRESULT,
    // 槽位 22: SetUINT64
    set_uint64:
        unsafe extern "system" fn(this: *mut c_void, key: *const GUID, value: u64) -> HRESULT,
    // 槽位 23: SetDouble
    _set_double: *const c_void,
    // 槽位 24: SetGUID
    set_guid: unsafe extern "system" fn(
        this: *mut c_void,
        key: *const GUID,
        value: *const GUID,
    ) -> HRESULT,
    // 槽位 25..=32: SetString .. CopyAllItems
    _pad_25_32: [*const c_void; 8],
}

/// `IMFMediaType` 继承 `IMFAttributes`（仅使用基类槽位 0..=32）。
#[repr(C)]
struct IMFMediaTypeVtbl {
    base: IMFAttributesVtbl,
}

/// `IMFSample` 虚表（`mfobjects.h`），继承 `IMFAttributes`，槽位 0..=42。
#[repr(C)]
struct IMFSampleVtbl {
    base: IMFAttributesVtbl,
    // 槽位 33..=35: GetSampleFlags, SetSampleFlags, GetSampleTime
    _pad_33_35: [*const c_void; 3],
    // 槽位 36: SetSampleTime
    set_sample_time: unsafe extern "system" fn(this: *mut c_void, sample_time: i64) -> HRESULT,
    // 槽位 37: GetSampleDuration
    _get_sample_duration: *const c_void,
    // 槽位 38: SetSampleDuration
    set_sample_duration:
        unsafe extern "system" fn(this: *mut c_void, sample_duration: i64) -> HRESULT,
    // 槽位 39..=40: GetBufferCount, GetBufferByIndex
    _pad_39_40: [*const c_void; 2],
    // 槽位 41: ConvertToContiguousBuffer
    convert_to_contiguous_buffer:
        unsafe extern "system" fn(this: *mut c_void, buffer: *mut *mut c_void) -> HRESULT,
    // 槽位 42: AddBuffer
    add_buffer: unsafe extern "system" fn(this: *mut c_void, buffer: *mut c_void) -> HRESULT,
}

/// `IMFMediaBuffer` 虚表（`mfobjects.h`），槽位 0..=6。
#[repr(C)]
struct IMFMediaBufferVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3: Lock
    lock: unsafe extern "system" fn(
        this: *mut c_void,
        buffer: *mut *mut u8,
        max_length: *mut u32,
        current_length: *mut u32,
    ) -> HRESULT,
    // 槽位 4: Unlock
    unlock: unsafe extern "system" fn(this: *mut c_void) -> HRESULT,
    // 槽位 5: GetCurrentLength
    _get_current_length: *const c_void,
    // 槽位 6: SetCurrentLength
    set_current_length:
        unsafe extern "system" fn(this: *mut c_void, current_length: u32) -> HRESULT,
}

/// `IMFTransform` 虚表（`mftransform.h`），槽位 0..=25。
#[repr(C)]
struct IMFTransformVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=6: GetStreamLimits, GetStreamCount, GetStreamIDs, GetInputStreamInfo
    _pad_03_06: [*const c_void; 4],
    // 槽位 7: GetOutputStreamInfo
    get_output_stream_info: unsafe extern "system" fn(
        this: *mut c_void,
        output_stream_id: u32,
        stream_info: *mut MftOutputStreamInfo,
    ) -> HRESULT,
    // 槽位 8: GetAttributes
    get_attributes:
        unsafe extern "system" fn(this: *mut c_void, attributes: *mut *mut c_void) -> HRESULT,
    // 槽位 9..=13: GetInputStreamAttributes .. GetInputAvailableType
    _pad_09_13: [*const c_void; 5],
    // 槽位 14: GetOutputAvailableType
    get_output_available_type: unsafe extern "system" fn(
        this: *mut c_void,
        output_stream_id: u32,
        type_index: u32,
        media_type: *mut *mut c_void,
    ) -> HRESULT,
    // 槽位 15: SetInputType
    set_input_type: unsafe extern "system" fn(
        this: *mut c_void,
        input_stream_id: u32,
        media_type: *mut c_void,
        flags: u32,
    ) -> HRESULT,
    // 槽位 16: SetOutputType
    set_output_type: unsafe extern "system" fn(
        this: *mut c_void,
        output_stream_id: u32,
        media_type: *mut c_void,
        flags: u32,
    ) -> HRESULT,
    // 槽位 17: GetInputCurrentType
    _get_input_current_type: *const c_void,
    // 槽位 18: GetOutputCurrentType
    get_output_current_type: unsafe extern "system" fn(
        this: *mut c_void,
        output_stream_id: u32,
        media_type: *mut *mut c_void,
    ) -> HRESULT,
    // 槽位 19..=22: GetInputStatus, GetOutputStatus, SetOutputBounds, ProcessEvent
    _pad_19_22: [*const c_void; 4],
    // 槽位 23: ProcessMessage
    process_message:
        unsafe extern "system" fn(this: *mut c_void, message: i32, param: usize) -> HRESULT,
    // 槽位 24: ProcessInput
    process_input: unsafe extern "system" fn(
        this: *mut c_void,
        input_stream_id: u32,
        sample: *mut c_void,
        flags: u32,
    ) -> HRESULT,
    // 槽位 25: ProcessOutput
    process_output: unsafe extern "system" fn(
        this: *mut c_void,
        flags: u32,
        output_buffer_count: u32,
        output_samples: *mut MftOutputDataBuffer,
        status: *mut u32,
    ) -> HRESULT,
}

/// `ICodecAPI` 虚表（`strmif.h` / `icodecapi.h`），槽位 0..=9。
#[repr(C)]
struct ICodecApiVtbl {
    base: IUnknown_Vtbl,
    // 槽位 3..=8: IsSupported, IsModifiable, GetParameterRange, GetParameterValues, GetDefaultValue, GetValue
    _pad_03_08: [*const c_void; 6],
    // 槽位 9: SetValue
    set_value: unsafe extern "system" fn(
        this: *mut c_void,
        api: *const GUID,
        value: *const Variant,
    ) -> HRESULT,
}

const _: () = {
    const PTR: usize = size_of::<*const c_void>();
    assert!(size_of::<IMFAttributesVtbl>() == 33 * PTR);
    assert!(offset_of!(IMFAttributesVtbl, get_uint32) == 7 * PTR);
    assert!(offset_of!(IMFAttributesVtbl, get_uint64) == 8 * PTR);
    assert!(offset_of!(IMFAttributesVtbl, get_guid) == 10 * PTR);
    assert!(offset_of!(IMFAttributesVtbl, get_blob) == 15 * PTR);
    assert!(offset_of!(IMFAttributesVtbl, set_uint32) == 21 * PTR);
    assert!(offset_of!(IMFAttributesVtbl, set_uint64) == 22 * PTR);
    assert!(offset_of!(IMFAttributesVtbl, set_guid) == 24 * PTR);
    assert!(offset_of!(IMFSampleVtbl, set_sample_time) == 36 * PTR);
    assert!(offset_of!(IMFSampleVtbl, set_sample_duration) == 38 * PTR);
    assert!(offset_of!(IMFSampleVtbl, convert_to_contiguous_buffer) == 41 * PTR);
    assert!(offset_of!(IMFSampleVtbl, add_buffer) == 42 * PTR);
    assert!(offset_of!(IMFMediaBufferVtbl, lock) == 3 * PTR);
    assert!(offset_of!(IMFMediaBufferVtbl, unlock) == 4 * PTR);
    assert!(offset_of!(IMFMediaBufferVtbl, set_current_length) == 6 * PTR);
    assert!(offset_of!(IMFTransformVtbl, get_output_stream_info) == 7 * PTR);
    assert!(offset_of!(IMFTransformVtbl, get_attributes) == 8 * PTR);
    assert!(offset_of!(IMFTransformVtbl, get_output_available_type) == 14 * PTR);
    assert!(offset_of!(IMFTransformVtbl, set_input_type) == 15 * PTR);
    assert!(offset_of!(IMFTransformVtbl, set_output_type) == 16 * PTR);
    assert!(offset_of!(IMFTransformVtbl, get_output_current_type) == 18 * PTR);
    assert!(offset_of!(IMFTransformVtbl, process_message) == 23 * PTR);
    assert!(offset_of!(IMFTransformVtbl, process_input) == 24 * PTR);
    assert!(offset_of!(IMFTransformVtbl, process_output) == 25 * PTR);
    assert!(offset_of!(ICodecApiVtbl, set_value) == 9 * PTR);
};

struct BufferLock<'a> {
    buf: &'a ComPtr<IMFMediaBufferVtbl>,
    ptr: *mut u8,
    max_len: usize,
    cur_len: usize,
}

impl<'a> BufferLock<'a> {
    fn lock(buf: &'a ComPtr<IMFMediaBufferVtbl>) -> Result<Self, PlatformError> {
        let mut ptr_out: *mut u8 = ptr::null_mut();
        let mut max_len: u32 = 0;
        let mut cur_len: u32 = 0;
        let lock_fn = buf.vtbl().lock;
        // SAFETY: `buf` 为有效 `IMFMediaBuffer`，三个输出指针均可写。
        let hr = unsafe { lock_fn(buf.as_ptr(), &mut ptr_out, &mut max_len, &mut cur_len) };
        check_hr("IMFMediaBuffer::Lock", hr)?;
        Ok(Self {
            buf,
            ptr: ptr_out,
            max_len: max_len as usize,
            cur_len: cur_len as usize,
        })
    }

    fn as_slice(&self) -> &[u8] {
        if self.ptr.is_null() || self.cur_len == 0 {
            return &[];
        }
        // SAFETY: `Lock` 保证在 `Unlock` 前 `ptr` 至少有 `cur_len` 字节可读。
        unsafe { std::slice::from_raw_parts(self.ptr, self.cur_len) }
    }

    fn write_from(&mut self, src: &[u8]) -> bool {
        if src.is_empty() {
            return true;
        }
        if self.ptr.is_null() || src.len() > self.max_len {
            return false;
        }
        // SAFETY: `Lock` 保证在 `Unlock` 前 `self.ptr` 指向至少 `self.max_len` 字节的独占可写缓冲区，
        // 且已校验 `!self.ptr.is_null()` 与 `src.len() <= self.max_len`；`src` 为调用方只读切片，
        // 与 COM 分配的 `IMFMediaBuffer` 内存不重叠。直接按字节拷贝避免将可能未初始化的缓冲构造为 `&mut [u8]`。
        unsafe { ptr::copy_nonoverlapping(src.as_ptr(), self.ptr, src.len()) };
        true
    }
}

impl Drop for BufferLock<'_> {
    fn drop(&mut self) {
        let unlock_fn = self.buf.vtbl().unlock;
        // SAFETY: 与 `BufferLock::lock` 中成功的 `Lock` 配对解锁。
        let _ = unsafe { unlock_fn(self.buf.as_ptr()) };
    }
}

const fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

const fn unpack_u64(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

fn guid_eq(a: GUID, b: GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

fn attr_set_guid(
    this: *mut c_void,
    vtbl: &IMFAttributesVtbl,
    key: &GUID,
    value: &GUID,
) -> Result<(), PlatformError> {
    let f = vtbl.set_guid;
    // SAFETY: `this` 为有效 `IMFAttributes`，`key` 与 `value` 为有效 GUID 指针。
    check_hr("IMFAttributes::SetGUID", unsafe { f(this, key, value) })
}

fn attr_set_u32(
    this: *mut c_void,
    vtbl: &IMFAttributesVtbl,
    key: &GUID,
    value: u32,
) -> Result<(), PlatformError> {
    let f = vtbl.set_uint32;
    // SAFETY: `this` 为有效 `IMFAttributes`，`key` 为有效 GUID 指针。
    check_hr("IMFAttributes::SetUINT32", unsafe { f(this, key, value) })
}

fn attr_set_u64(
    this: *mut c_void,
    vtbl: &IMFAttributesVtbl,
    key: &GUID,
    value: u64,
) -> Result<(), PlatformError> {
    let f = vtbl.set_uint64;
    // SAFETY: `this` 为有效 `IMFAttributes`，`key` 为有效 GUID 指针。
    check_hr("IMFAttributes::SetUINT64", unsafe { f(this, key, value) })
}

fn attr_get_u32(this: *mut c_void, vtbl: &IMFAttributesVtbl, key: &GUID) -> Option<u32> {
    let mut val: u32 = 0;
    let f = vtbl.get_uint32;
    // SAFETY: `this` 为有效 `IMFAttributes`，`key` 与 `val` 均有效。
    (unsafe { f(this, key, &mut val) } >= 0).then_some(val)
}

fn attr_get_u64(this: *mut c_void, vtbl: &IMFAttributesVtbl, key: &GUID) -> Option<u64> {
    let mut val: u64 = 0;
    let f = vtbl.get_uint64;
    // SAFETY: `this` 为有效 `IMFAttributes`，`key` 与 `val` 均有效。
    (unsafe { f(this, key, &mut val) } >= 0).then_some(val)
}

fn attr_get_guid(this: *mut c_void, vtbl: &IMFAttributesVtbl, key: &GUID) -> Option<GUID> {
    let mut val = GUID::from_u128(0);
    let f = vtbl.get_guid;
    // SAFETY: `this` 为有效 `IMFAttributes`，`key` 与 `val` 均有效。
    (unsafe { f(this, key, &mut val) } >= 0).then_some(val)
}

fn attr_get_video_area(
    this: *mut c_void,
    vtbl: &IMFAttributesVtbl,
    key: &GUID,
) -> Option<MfVideoArea> {
    let mut area = MfVideoArea::default();
    let mut written: u32 = 0;
    let f = vtbl.get_blob;
    // SAFETY: `this` 为有效 `IMFAttributes`，`area` 为 16 字节可写 `MfVideoArea` 缓冲。
    let hr = unsafe {
        f(
            this,
            key,
            (&raw mut area).cast::<u8>(),
            size_of::<MfVideoArea>() as u32,
            &mut written,
        )
    };
    (hr >= 0 && written as usize == size_of::<MfVideoArea>()).then_some(area)
}

fn codec_set_bool(api: &ComPtr<ICodecApiVtbl>, key: &GUID, value: bool) -> bool {
    let v = Variant::from_bool(value);
    let f = api.vtbl().set_value;
    // SAFETY: `api` 为有效 `ICodecAPI`，`key` 与 `v` 均有效且不含需释放资源。
    unsafe { f(api.as_ptr(), key, &v) >= 0 }
}

fn codec_set_u32(api: &ComPtr<ICodecApiVtbl>, key: &GUID, value: u32) -> bool {
    let v = Variant::from_u32(value);
    let f = api.vtbl().set_value;
    // SAFETY: `api` 为有效 `ICodecAPI`，`key` 与 `v` 均有效且不含需释放资源。
    unsafe { f(api.as_ptr(), key, &v) >= 0 }
}

fn create_mft(clsid: &GUID, name: &str) -> Result<ComPtr<IMFTransformVtbl>, PlatformError> {
    let mut raw: *mut c_void = ptr::null_mut();
    // SAFETY: `clsid` 与 `IID_IMF_TRANSFORM` 有效，`raw` 为可写输出指针。
    let hr = unsafe {
        CoCreateInstance(
            clsid,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IMF_TRANSFORM,
            &mut raw,
        )
    };
    check_hr(name, hr)?;
    // SAFETY: `CoCreateInstance` 成功返回带引用计数的 `IMFTransform` 指针。
    unsafe { ComPtr::from_raw(raw) }
        .ok_or_else(|| PlatformError::Failed(format!("{name} 返回空指针")))
}

fn create_media_type(api: MfApi) -> Result<ComPtr<IMFMediaTypeVtbl>, PlatformError> {
    let mut raw: *mut c_void = ptr::null_mut();
    // SAFETY: `MFCreateMediaType` 接收有效可写输出指针。
    check_hr("MFCreateMediaType", unsafe {
        (api.create_media_type)(&mut raw)
    })?;
    // SAFETY: `MFCreateMediaType` 成功返回带引用计数的 `IMFMediaType`。
    unsafe { ComPtr::from_raw(raw) }
        .ok_or_else(|| PlatformError::Failed("IMFMediaType 返回空指针".to_owned()))
}

fn create_sample_with_capacity(
    api: MfApi,
    capacity: u32,
) -> Result<(ComPtr<IMFSampleVtbl>, ComPtr<IMFMediaBufferVtbl>), PlatformError> {
    let mut sample_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `MFCreateSample` 接收有效可写输出指针。
    check_hr("MFCreateSample", unsafe {
        (api.create_sample)(&mut sample_raw)
    })?;
    // SAFETY: `MFCreateSample` 成功返回带引用计数的 `IMFSample`。
    let sample: ComPtr<IMFSampleVtbl> = unsafe { ComPtr::from_raw(sample_raw) }
        .ok_or_else(|| PlatformError::Failed("IMFSample 返回空指针".to_owned()))?;

    let mut buf_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `MFCreateMemoryBuffer` 接收容量与有效可写输出指针。
    check_hr("MFCreateMemoryBuffer", unsafe {
        (api.create_memory_buffer)(capacity, &mut buf_raw)
    })?;
    // SAFETY: `MFCreateMemoryBuffer` 成功返回带引用计数的 `IMFMediaBuffer`。
    let buffer: ComPtr<IMFMediaBufferVtbl> = unsafe { ComPtr::from_raw(buf_raw) }
        .ok_or_else(|| PlatformError::Failed("IMFMediaBuffer 返回空指针".to_owned()))?;

    let add_buffer = sample.vtbl().add_buffer;
    // SAFETY: `sample` 与 `buffer` 均有效。
    check_hr("IMFSample::AddBuffer", unsafe {
        add_buffer(sample.as_ptr(), buffer.as_ptr())
    })?;
    Ok((sample, buffer))
}

fn create_input_sample(
    api: MfApi,
    data: &[u8],
    pts_100ns: i64,
    dur_100ns: i64,
) -> Result<ComPtr<IMFSampleVtbl>, PlatformError> {
    let len = u32::try_from(data.len())
        .map_err(|_| PlatformError::Failed("MF 输入帧超出 u32 长度".to_owned()))?;
    let (sample, buffer) = create_sample_with_capacity(api, len.max(1))?;
    if !data.is_empty() {
        let mut locked = BufferLock::lock(&buffer)?;
        if !locked.write_from(data) {
            return Err(PlatformError::Failed("IMFMediaBuffer 容量不足".to_owned()));
        }
        drop(locked);
        let set_len = buffer.vtbl().set_current_length;
        // SAFETY: `buffer` 已解锁且 `len <= max_len`。
        check_hr("IMFMediaBuffer::SetCurrentLength", unsafe {
            set_len(buffer.as_ptr(), len)
        })?;
    }
    let set_time = sample.vtbl().set_sample_time;
    // SAFETY: `sample` 有效。
    check_hr("IMFSample::SetSampleTime", unsafe {
        set_time(sample.as_ptr(), pts_100ns)
    })?;
    let set_dur = sample.vtbl().set_sample_duration;
    // SAFETY: `sample` 有效。
    check_hr("IMFSample::SetSampleDuration", unsafe {
        set_dur(sample.as_ptr(), dur_100ns)
    })?;
    Ok(sample)
}

fn mft_process_message(mft: &ComPtr<IMFTransformVtbl>, msg: i32) {
    let f = mft.vtbl().process_message;
    // SAFETY: `mft` 有效，流式通知消息 `ulParam` 为 0。
    let _ = unsafe { f(mft.as_ptr(), msg, 0) };
}

fn mft_enable_low_latency_attr(mft: &ComPtr<IMFTransformVtbl>) {
    let mut raw: *mut c_void = ptr::null_mut();
    let f = mft.vtbl().get_attributes;
    // SAFETY: `mft` 有效，`raw` 为可写输出指针。
    if unsafe { f(mft.as_ptr(), &mut raw) } < 0 {
        return;
    }
    // SAFETY: `GetAttributes` 成功返回带引用计数的 `IMFAttributes`。
    if let Some(attrs) = unsafe { ComPtr::<IMFAttributesVtbl>::from_raw(raw) } {
        let _ = attr_set_u32(attrs.as_ptr(), attrs.vtbl(), &MF_LOW_LATENCY, 1);
    }
}

fn mft_get_output_info(
    mft: &ComPtr<IMFTransformVtbl>,
    fallback_size: u32,
) -> Result<(bool, u32), PlatformError> {
    let mut info = MftOutputStreamInfo::default();
    let f = mft.vtbl().get_output_stream_info;
    // SAFETY: `mft` 有效，`info` 为可写输出指针。
    check_hr("IMFTransform::GetOutputStreamInfo", unsafe {
        f(mft.as_ptr(), 0, &mut info)
    })?;
    let provides =
        (info.dw_flags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))
            != 0;
    let size = info.cb_size.max(fallback_size).max(4096);
    Ok((provides, size))
}

fn sample_to_contiguous(
    sample: &ComPtr<IMFSampleVtbl>,
) -> Result<ComPtr<IMFMediaBufferVtbl>, PlatformError> {
    let mut raw: *mut c_void = ptr::null_mut();
    let f = sample.vtbl().convert_to_contiguous_buffer;
    // SAFETY: `sample` 有效，`raw` 为可写输出指针。
    check_hr("IMFSample::ConvertToContiguousBuffer", unsafe {
        f(sample.as_ptr(), &mut raw)
    })?;
    // SAFETY: `ConvertToContiguousBuffer` 成功返回带引用计数的 `IMFMediaBuffer`。
    unsafe { ComPtr::from_raw(raw) }
        .ok_or_else(|| PlatformError::Failed("ConvertToContiguousBuffer 返回空指针".to_owned()))
}

enum ProcessOut {
    Sample {
        sample: ComPtr<IMFSampleVtbl>,
        status: u32,
    },
    NeedMoreInput,
    StreamChange,
}

fn mft_process_output(
    api: MfApi,
    mft: &ComPtr<IMFTransformVtbl>,
    mft_provides: bool,
    alloc_size: u32,
) -> Result<ProcessOut, PlatformError> {
    let owned_sample = if mft_provides {
        None
    } else {
        Some(create_sample_with_capacity(api, alloc_size)?.0)
    };
    let mut out = MftOutputDataBuffer {
        dw_stream_id: 0,
        p_sample: owned_sample.as_ref().map_or(ptr::null_mut(), ComPtr::as_ptr),
        dw_status: 0,
        p_events: ptr::null_mut(),
    };
    let mut status: u32 = 0;
    let f = mft.vtbl().process_output;
    // SAFETY: `mft` 有效，`out` 与 `status` 为有效可写指针；`p_sample` 按流标志提供或置空。
    let hr = unsafe { f(mft.as_ptr(), 0, 1, &mut out, &mut status) };

    if !out.p_events.is_null() {
        // SAFETY: 若 MFT 返回 `pEvents` 集合，其带一次引用计数由调用方释放。
        let _events = unsafe { ComPtr::<IUnknown_Vtbl>::from_raw(out.p_events) };
    }

    if hr == MF_E_TRANSFORM_NEED_MORE_INPUT {
        return Ok(ProcessOut::NeedMoreInput);
    }
    if hr == MF_E_TRANSFORM_STREAM_CHANGE {
        if mft_provides && !out.p_sample.is_null() {
            // SAFETY: 防御性释放 MFT 在流变更时可能附带的样本。
            let _ = unsafe { ComPtr::<IMFSampleVtbl>::from_raw(out.p_sample) };
        }
        return Ok(ProcessOut::StreamChange);
    }
    if hr < 0 {
        if mft_provides && !out.p_sample.is_null() {
            // SAFETY: 防御性释放失败路径下 MFT 可能返回的样本。
            let _ = unsafe { ComPtr::<IMFSampleVtbl>::from_raw(out.p_sample) };
        }
        return Err(hr_err("IMFTransform::ProcessOutput", hr));
    }

    let sample = if let Some(s) = owned_sample {
        s
    } else {
        // SAFETY: 当 `mft_provides` 为真且 `ProcessOutput` 成功时，`p_sample` 归调用方所有。
        match unsafe { ComPtr::<IMFSampleVtbl>::from_raw(out.p_sample) } {
            Some(s) => s,
            None => return Ok(ProcessOut::NeedMoreInput),
        }
    };
    Ok(ProcessOut::Sample {
        sample,
        status: out.dw_status,
    })
}

/// 扫描 Annex B 字节流，检测是否包含 IDR（NAL type 5）或 SPS（NAL type 7）。
fn annex_b_is_keyframe(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        let start_len = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 4 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        let nal_idx = i + start_len;
        if nal_idx < data.len() {
            let nal_type = data[nal_idx] & 0x1F;
            if nal_type == 5 || nal_type == 7 {
                return true;
            }
        }
        i = nal_idx + 1;
    }
    false
}

/// 编码器核心（严格运行于其独占工作线程；字段按声明顺序释放）。
struct EncoderCore {
    codec_api: Option<ComPtr<ICodecApiVtbl>>,
    mft: ComPtr<IMFTransformVtbl>,
    mf: MfGuard,
    _com: ComGuard,
    width: u32,
    height: u32,
    frame_dur_100ns: i64,
    frame_index: u64,
    mft_provides: bool,
    out_buf_size: u32,
}

impl EncoderCore {
    fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, PlatformError> {
        let com = ComGuard::init()?;
        let mf = MfGuard::init()?;
        let api = mf.api;
        let mft = create_mft(&CLSID_CMSH264_ENCODER_MFT, "CoCreateInstance(H264Encoder)")?;
        // SAFETY: `ICodecApiVtbl` 与 `IID_ICODEC_API` 精确匹配。
        let codec_api = unsafe { mft.query_interface::<ICodecApiVtbl>(&IID_ICODEC_API) }.ok();

        mft_enable_low_latency_attr(&mft);
        let applied_before = configure_encoder_codec_api(codec_api.as_ref());

        // CMSH264EncoderMFT 要求先设置输出类型（H.264），再设置输入类型（NV12）。
        let out_type = create_media_type(api)?;
        let out_vtbl = &out_type.vtbl().base;
        attr_set_guid(out_type.as_ptr(), out_vtbl, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO)?;
        attr_set_guid(out_type.as_ptr(), out_vtbl, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_H264)?;
        attr_set_u32(out_type.as_ptr(), out_vtbl, &MF_MT_AVG_BITRATE, bitrate)?;
        attr_set_u32(
            out_type.as_ptr(),
            out_vtbl,
            &MF_MT_INTERLACE_MODE,
            MF_VIDEO_INTERLACE_PROGRESSIVE,
        )?;
        attr_set_u64(
            out_type.as_ptr(),
            out_vtbl,
            &MF_MT_FRAME_SIZE,
            pack_u64(width, height),
        )?;
        attr_set_u64(
            out_type.as_ptr(),
            out_vtbl,
            &MF_MT_FRAME_RATE,
            pack_u64(fps, 1),
        )?;
        attr_set_u64(
            out_type.as_ptr(),
            out_vtbl,
            &MF_MT_PIXEL_ASPECT_RATIO,
            pack_u64(1, 1),
        )?;
        attr_set_u32(
            out_type.as_ptr(),
            out_vtbl,
            &MF_MT_MPEG2_PROFILE,
            E_AVENC_H264_VPROFILE_MAIN,
        )?;

        let set_output = mft.vtbl().set_output_type;
        // SAFETY: `mft` 与 `out_type` 均有效。
        check_hr("IMFTransform::SetOutputType(H264)", unsafe {
            set_output(mft.as_ptr(), 0, out_type.as_ptr(), 0)
        })?;

        let in_type = create_media_type(api)?;
        let in_vtbl = &in_type.vtbl().base;
        attr_set_guid(in_type.as_ptr(), in_vtbl, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO)?;
        attr_set_guid(in_type.as_ptr(), in_vtbl, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_NV12)?;
        attr_set_u32(
            in_type.as_ptr(),
            in_vtbl,
            &MF_MT_INTERLACE_MODE,
            MF_VIDEO_INTERLACE_PROGRESSIVE,
        )?;
        attr_set_u64(
            in_type.as_ptr(),
            in_vtbl,
            &MF_MT_FRAME_SIZE,
            pack_u64(width, height),
        )?;
        attr_set_u64(
            in_type.as_ptr(),
            in_vtbl,
            &MF_MT_FRAME_RATE,
            pack_u64(fps, 1),
        )?;
        attr_set_u64(
            in_type.as_ptr(),
            in_vtbl,
            &MF_MT_PIXEL_ASPECT_RATIO,
            pack_u64(1, 1),
        )?;
        attr_set_u32(in_type.as_ptr(), in_vtbl, &MF_MT_DEFAULT_STRIDE, width)?;
        attr_set_u32(
            in_type.as_ptr(),
            in_vtbl,
            &MF_MT_YUV_MATRIX,
            MF_VIDEO_TRANSFER_MATRIX_BT709,
        )?;
        attr_set_u32(
            in_type.as_ptr(),
            in_vtbl,
            &MF_MT_VIDEO_NOMINAL_RANGE,
            MF_NOMINAL_RANGE_16_235,
        )?;

        let set_input = mft.vtbl().set_input_type;
        // SAFETY: `mft` 与 `in_type` 均有效。
        check_hr("IMFTransform::SetInputType(NV12)", unsafe {
            set_input(mft.as_ptr(), 0, in_type.as_ptr(), 0)
        })?;

        if !applied_before {
            let _ = configure_encoder_codec_api(codec_api.as_ref());
        }
        if let Some(ca) = &codec_api {
            let _ = codec_set_u32(ca, &CODECAPI_AVENC_COMMON_MEAN_BIT_RATE, bitrate);
        }

        let fallback = width.saturating_mul(height).max(256 * 1024);
        let (mft_provides, out_buf_size) = mft_get_output_info(&mft, fallback)?;
        mft_process_message(&mft, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING);
        mft_process_message(&mft, MFT_MESSAGE_NOTIFY_START_OF_STREAM);

        Ok(Self {
            codec_api,
            mft,
            mf,
            _com: com,
            width,
            height,
            frame_dur_100ns: (10_000_000i64 / i64::from(fps)).max(1),
            frame_index: 0,
            mft_provides,
            out_buf_size,
        })
    }

    fn set_bitrate(&mut self, bitrate: u32) {
        if let Some(ca) = &self.codec_api {
            let _ = codec_set_u32(ca, &CODECAPI_AVENC_COMMON_MEAN_BIT_RATE, bitrate);
        }
    }

    fn encode(
        &mut self,
        nv12: &[u8],
        force_keyframe: bool,
    ) -> Result<Option<EncodedVideo>, PlatformError> {
        if force_keyframe
            && let Some(ca) = &self.codec_api
        {
            let _ = codec_set_u32(ca, &CODECAPI_AVENC_VIDEO_FORCE_KEY_FRAME, 1);
        }
        let pts = (self.frame_index as i64).saturating_mul(self.frame_dur_100ns);
        self.frame_index = self.frame_index.wrapping_add(1);
        let input = create_input_sample(self.mf.api, nv12, pts, self.frame_dur_100ns)?;

        let process_input = self.mft.vtbl().process_input;
        // SAFETY: `self.mft` 与 `input` 均有效。
        let mut hr = unsafe { process_input(self.mft.as_ptr(), 0, input.as_ptr(), 0) };
        let mut drained = None;
        if hr == MF_E_NOTACCEPTING {
            drained = self.drain_output()?;
            // SAFETY: 已排空待取输出，重试提交同一有效输入样本。
            hr = unsafe { process_input(self.mft.as_ptr(), 0, input.as_ptr(), 0) };
        }
        check_hr("IMFTransform::ProcessInput(encode)", hr)?;

        match self.drain_output()? {
            Some(v) => Ok(Some(v)),
            None => Ok(drained),
        }
    }

    fn drain_output(&mut self) -> Result<Option<EncodedVideo>, PlatformError> {
        let mut latest: Option<EncodedVideo> = None;
        for _ in 0..8 {
            match mft_process_output(self.mf.api, &self.mft, self.mft_provides, self.out_buf_size)?
            {
                ProcessOut::NeedMoreInput => break,
                ProcessOut::StreamChange => {
                    let fallback = self.width.saturating_mul(self.height).max(256 * 1024);
                    (self.mft_provides, self.out_buf_size) =
                        mft_get_output_info(&self.mft, fallback)?;
                }
                ProcessOut::Sample { sample, status } => {
                    let buf = sample_to_contiguous(&sample)?;
                    let locked = BufferLock::lock(&buf)?;
                    let data = locked.as_slice().to_vec();
                    drop(locked);
                    let clean_point = attr_get_u32(
                        sample.as_ptr(),
                        &sample.vtbl().base,
                        &MF_SAMPLE_EXTENSION_CLEAN_POINT,
                    )
                    .unwrap_or(0)
                        != 0;
                    if !data.is_empty() {
                        let keyframe = clean_point || annex_b_is_keyframe(&data);
                        latest = Some(EncodedVideo { keyframe, data });
                    }
                    if (status & MFT_OUTPUT_DATA_BUFFER_INCOMPLETE) == 0 && latest.is_some() {
                        break;
                    }
                }
            }
        }
        Ok(latest)
    }
}

fn configure_encoder_codec_api(codec_api: Option<&ComPtr<ICodecApiVtbl>>) -> bool {
    let Some(ca) = codec_api else {
        return false;
    };
    let ok_ll = codec_set_bool(ca, &CODECAPI_AV_LOW_LATENCY_MODE, true);
    let ok_b = codec_set_u32(ca, &CODECAPI_AVENC_MPV_DEFAULT_B_PICTURE_COUNT, 0);
    let ok_rc = codec_set_u32(
        ca,
        &CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE,
        E_AVENC_COMMON_RATE_CONTROL_LOW_DELAY_VBR,
    ) || codec_set_u32(
        ca,
        &CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE,
        E_AVENC_COMMON_RATE_CONTROL_UNCONSTRAINED_VBR,
    );
    ok_ll && ok_b && ok_rc
}

enum EncodeCmd {
    Encode {
        nv12: Vec<u8>,
        force_keyframe: bool,
        reply: mpsc::SyncSender<Result<Option<EncodedVideo>, PlatformError>>,
    },
    SetBitrate(u32),
}

/// Media Foundation H.264 编码器。
pub(crate) struct MfH264Encoder {
    width: u32,
    height: u32,
    tx: Option<mpsc::Sender<EncodeCmd>>,
    thread: Option<JoinHandle<()>>,
}

impl MfH264Encoder {
    pub(crate) fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, PlatformError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(PlatformError::Failed(format!(
                "H.264 编码尺寸必须为正偶数：{width}x{height}"
            )));
        }
        let fps = fps.clamp(1, 240);
        let bitrate = bitrate.max(MIN_BITRATE);
        let (tx, rx) = mpsc::channel::<EncodeCmd>();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("rf-win-mf-enc".to_owned())
            .spawn(move || match EncoderCore::new(width, height, fps, bitrate) {
                Ok(mut core) => {
                    let _ = ready_tx.send(Ok(()));
                    while let Ok(cmd) = rx.recv() {
                        match cmd {
                            EncodeCmd::Encode {
                                nv12,
                                force_keyframe,
                                reply,
                            } => {
                                let _ = reply.send(core.encode(&nv12, force_keyframe));
                            }
                            EncodeCmd::SetBitrate(br) => core.set_bitrate(br),
                        }
                    }
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|e| PlatformError::Failed(format!("启动 MF 编码线程失败：{e}")))?;

        match ready_rx.recv_timeout(MF_OP_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                width,
                height,
                tx: Some(tx),
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                join_bounded(thread, std::time::Duration::from_millis(150));
                Err(e)
            }
            Err(_) => {
                drop(tx);
                join_bounded(thread, std::time::Duration::from_millis(150));
                Err(PlatformError::Failed("MF 编码线程初始化超时或未就绪".to_owned()))
            }
        }
    }
}

impl VideoEncoder for MfH264Encoder {
    fn encode(
        &mut self,
        frame: &ScreenFrame,
        force_keyframe: bool,
    ) -> Result<Option<EncodedVideo>, PlatformError> {
        if frame.width != self.width || frame.height != self.height {
            return Err(PlatformError::Failed(format!(
                "输入帧尺寸 {}x{} 与编码器配置 {}x{} 不一致",
                frame.width, frame.height, self.width, self.height
            )));
        }
        let nv12_len = (self.width as usize) * (self.height as usize) * 3 / 2;
        let mut nv12 = vec![0u8; nv12_len];
        bgra_to_nv12(
            frame.width,
            frame.height,
            &frame.data,
            frame.stride,
            YuvMatrix::Bt709,
            ColorRange::Limited,
            &mut nv12,
        )
        .map_err(|e| PlatformError::Failed(format!("BGRA→NV12 转换失败：{e}")))?;

        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| PlatformError::Failed("MF 编码器已关闭".to_owned()))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(EncodeCmd::Encode {
            nv12,
            force_keyframe,
            reply: reply_tx,
        })
        .map_err(|_| PlatformError::Failed("MF 编码线程已退出".to_owned()))?;
        reply_rx
            .recv_timeout(MF_OP_TIMEOUT)
            .map_err(|_| PlatformError::Failed("MF 编码线程响应超时或已退出".to_owned()))?
    }

    fn set_bitrate(&mut self, bitrate: u32) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(EncodeCmd::SetBitrate(bitrate.max(MIN_BITRATE)));
        }
    }
}

impl Drop for MfH264Encoder {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            join_bounded(t, std::time::Duration::from_millis(150));
        }
    }
}

/// 解码器核心（严格运行于其独占工作线程；字段按声明顺序释放）。
struct DecoderCore {
    mft: ComPtr<IMFTransformVtbl>,
    mf: MfGuard,
    _com: ComGuard,
    coded_w: u32,
    coded_h: u32,
    vis_w: u32,
    vis_h: u32,
    stride: usize,
    matrix: YuvMatrix,
    range: ColorRange,
    mft_provides: bool,
    out_buf_size: u32,
    pts_100ns: i64,
}

impl DecoderCore {
    fn new() -> Result<Self, PlatformError> {
        let com = ComGuard::init()?;
        let mf = MfGuard::init()?;
        let api = mf.api;
        let mft = create_mft(&CLSID_CMSH264_DECODER_MFT, "CoCreateInstance(H264Decoder)")?;

        mft_enable_low_latency_attr(&mft);
        // SAFETY: `ICodecApiVtbl` 与 `IID_ICODEC_API` 精确匹配。
        if let Ok(ca) = unsafe { mft.query_interface::<ICodecApiVtbl>(&IID_ICODEC_API) } {
            let _ = codec_set_bool(&ca, &CODECAPI_AV_LOW_LATENCY_MODE, true);
        }

        let in_type = create_media_type(api)?;
        let in_vtbl = &in_type.vtbl().base;
        attr_set_guid(in_type.as_ptr(), in_vtbl, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO)?;
        attr_set_guid(in_type.as_ptr(), in_vtbl, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_H264)?;
        attr_set_u32(
            in_type.as_ptr(),
            in_vtbl,
            &MF_MT_INTERLACE_MODE,
            MF_VIDEO_INTERLACE_PROGRESSIVE,
        )?;
        let set_input = mft.vtbl().set_input_type;
        // SAFETY: `mft` 与 `in_type` 均有效。
        check_hr("IMFTransform::SetInputType(H264)", unsafe {
            set_input(mft.as_ptr(), 0, in_type.as_ptr(), 0)
        })?;

        let mut core = Self {
            mft,
            mf,
            _com: com,
            coded_w: 0,
            coded_h: 0,
            vis_w: 0,
            vis_h: 0,
            stride: 0,
            matrix: YuvMatrix::Bt709,
            range: ColorRange::Limited,
            mft_provides: true,
            out_buf_size: 0,
            pts_100ns: 0,
        };
        // 预先选择 NV12 输出；若首帧 SPS 到达前 MFT 尚未暴露有效尺寸，会在 `STREAM_CHANGE` 时刷新。
        let _ = core.select_nv12_output();
        mft_process_message(&core.mft, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING);
        mft_process_message(&core.mft, MFT_MESSAGE_NOTIFY_START_OF_STREAM);
        Ok(core)
    }

    fn select_nv12_output(&mut self) -> Result<(), PlatformError> {
        let get_avail = self.mft.vtbl().get_output_available_type;
        let mut chosen: Option<ComPtr<IMFMediaTypeVtbl>> = None;
        for idx in 0..64u32 {
            let mut raw: *mut c_void = ptr::null_mut();
            // SAFETY: `self.mft` 有效，`raw` 为可写输出指针。
            let hr = unsafe { get_avail(self.mft.as_ptr(), 0, idx, &mut raw) };
            if hr == MF_E_NO_MORE_TYPES {
                break;
            }
            check_hr("IMFTransform::GetOutputAvailableType", hr)?;
            // SAFETY: `GetOutputAvailableType` 成功返回带引用计数的 `IMFMediaType`。
            let Some(mt) = (unsafe { ComPtr::<IMFMediaTypeVtbl>::from_raw(raw) }) else {
                continue;
            };
            if attr_get_guid(mt.as_ptr(), &mt.vtbl().base, &MF_MT_SUBTYPE)
                .is_some_and(|g| guid_eq(g, MF_VIDEO_FORMAT_NV12))
            {
                chosen = Some(mt);
                break;
            }
        }
        let mt = chosen
            .ok_or_else(|| PlatformError::Failed("H.264 解码器未提供 NV12 输出格式".to_owned()))?;
        let set_output = self.mft.vtbl().set_output_type;
        // SAFETY: `self.mft` 与 `mt` 均有效。
        check_hr("IMFTransform::SetOutputType(NV12)", unsafe {
            set_output(self.mft.as_ptr(), 0, mt.as_ptr(), 0)
        })?;

        let mut cur_raw: *mut c_void = ptr::null_mut();
        let get_cur = self.mft.vtbl().get_output_current_type;
        // SAFETY: `self.mft` 有效，`cur_raw` 为可写输出指针。
        let cur = if unsafe { get_cur(self.mft.as_ptr(), 0, &mut cur_raw) } >= 0 {
            // SAFETY: `GetOutputCurrentType` 成功返回带引用计数的 `IMFMediaType`。
            unsafe { ComPtr::<IMFMediaTypeVtbl>::from_raw(cur_raw) }.unwrap_or(mt)
        } else {
            mt
        };

        let vtbl = &cur.vtbl().base;
        if let Some(size_u64) = attr_get_u64(cur.as_ptr(), vtbl, &MF_MT_FRAME_SIZE) {
            let (w, h) = unpack_u64(size_u64);
            self.coded_w = w;
            self.coded_h = h;
            let mut vis_w = w;
            let mut vis_h = h;
            if let Some(area) = attr_get_video_area(cur.as_ptr(), vtbl, &MF_MT_MINIMUM_DISPLAY_APERTURE)
                && area.width > 0
                && area.height > 0
            {
                vis_w = (area.width as u32).min(w);
                vis_h = (area.height as u32).min(h);
            }
            self.vis_w = vis_w & !1;
            self.vis_h = vis_h & !1;
        }
        let raw_stride = attr_get_u32(cur.as_ptr(), vtbl, &MF_MT_DEFAULT_STRIDE)
            .map(|v| (v as i32).unsigned_abs())
            .unwrap_or(0);
        self.stride = raw_stride.max(self.coded_w) as usize;
        self.matrix = match attr_get_u32(cur.as_ptr(), vtbl, &MF_MT_YUV_MATRIX) {
            Some(2) => YuvMatrix::Bt601,
            _ => YuvMatrix::Bt709,
        };
        self.range = match attr_get_u32(cur.as_ptr(), vtbl, &MF_MT_VIDEO_NOMINAL_RANGE) {
            Some(1) => ColorRange::Full,
            _ => ColorRange::Limited,
        };
        let fallback = (self.stride as u32)
            .saturating_mul(self.coded_h)
            .saturating_mul(3)
            / 2;
        (self.mft_provides, self.out_buf_size) = mft_get_output_info(&self.mft, fallback)?;
        Ok(())
    }

    fn decode(&mut self, annex_b: &[u8]) -> Result<Option<ScreenFrame>, PlatformError> {
        if annex_b.is_empty() {
            return Ok(None);
        }
        let pts = self.pts_100ns;
        self.pts_100ns = self.pts_100ns.saturating_add(DEFAULT_DECODE_DURATION_100NS);
        let input = create_input_sample(self.mf.api, annex_b, pts, DEFAULT_DECODE_DURATION_100NS)?;

        let process_input = self.mft.vtbl().process_input;
        // SAFETY: `self.mft` 与 `input` 均有效。
        let mut hr = unsafe { process_input(self.mft.as_ptr(), 0, input.as_ptr(), 0) };
        let mut latest = None;
        if hr == MF_E_NOTACCEPTING {
            latest = self.drain_output()?;
            // SAFETY: 已排空待取输出，重试提交同一有效输入样本。
            hr = unsafe { process_input(self.mft.as_ptr(), 0, input.as_ptr(), 0) };
        }
        check_hr("IMFTransform::ProcessInput(decode)", hr)?;

        if let Some(frame) = self.drain_output()? {
            latest = Some(frame);
        }
        Ok(latest)
    }

    fn drain_output(&mut self) -> Result<Option<ScreenFrame>, PlatformError> {
        let mut latest: Option<ScreenFrame> = None;
        for _ in 0..16 {
            match mft_process_output(self.mf.api, &self.mft, self.mft_provides, self.out_buf_size)?
            {
                ProcessOut::NeedMoreInput => break,
                ProcessOut::StreamChange => {
                    self.select_nv12_output()?;
                }
                ProcessOut::Sample { sample, status } => {
                    if let Some(frame) = self.convert_sample(&sample)? {
                        latest = Some(frame);
                    }
                    if (status & MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE) != 0 {
                        self.select_nv12_output()?;
                    }
                }
            }
        }
        Ok(latest)
    }

    fn convert_sample(
        &self,
        sample: &ComPtr<IMFSampleVtbl>,
    ) -> Result<Option<ScreenFrame>, PlatformError> {
        if self.vis_w < 2 || self.vis_h < 2 || self.stride < self.vis_w as usize {
            return Ok(None);
        }
        let buf = sample_to_contiguous(sample)?;
        let locked = BufferLock::lock(&buf)?;
        let nv12 = locked.as_slice();
        let w = self.vis_w;
        let h = self.vis_h;
        let out_stride = w as usize * 4;
        let mut bgra = vec![0u8; out_stride * h as usize];

        let coded_h = self.coded_h.max(h) as usize;
        let y_coded_len = self.stride.saturating_mul(coded_h);
        let uv_need = self.stride.saturating_mul((h as usize) / 2);
        if coded_h != h as usize && nv12.len() >= y_coded_len.saturating_add(uv_need) {
            let (y, uv) = nv12.split_at(y_coded_len);
            convert_yuv_to_rgb(
                w,
                h,
                YuvPlaneData::Nv12 {
                    y,
                    uv,
                    y_stride: self.stride,
                    uv_stride: self.stride,
                },
                self.matrix,
                self.range,
                PackedFormat::Bgra8,
                &mut bgra,
                out_stride,
            )
            .map_err(|e| PlatformError::Failed(format!("NV12→BGRA 转换失败：{e}")))?;
        } else {
            nv12_to_bgra(w, h, nv12, self.stride, self.matrix, self.range, &mut bgra)
                .map_err(|e| PlatformError::Failed(format!("NV12→BGRA 转换失败：{e}")))?;
        }
        drop(locked);
        Ok(Some(ScreenFrame {
            width: w,
            height: h,
            stride: out_stride,
            data: bgra,
        }))
    }
}

struct DecodeCmd {
    annex_b: Vec<u8>,
    reply: mpsc::SyncSender<Result<Option<ScreenFrame>, PlatformError>>,
}

/// Media Foundation H.264 解码器。
pub(crate) struct MfH264Decoder {
    tx: Option<mpsc::Sender<DecodeCmd>>,
    thread: Option<JoinHandle<()>>,
}

impl MfH264Decoder {
    pub(crate) fn new() -> Result<Self, PlatformError> {
        let (tx, rx) = mpsc::channel::<DecodeCmd>();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("rf-win-mf-dec".to_owned())
            .spawn(move || match DecoderCore::new() {
                Ok(mut core) => {
                    let _ = ready_tx.send(Ok(()));
                    while let Ok(cmd) = rx.recv() {
                        let _ = cmd.reply.send(core.decode(&cmd.annex_b));
                    }
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|e| PlatformError::Failed(format!("启动 MF 解码线程失败：{e}")))?;

        match ready_rx.recv_timeout(MF_OP_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                tx: Some(tx),
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                join_bounded(thread, std::time::Duration::from_millis(150));
                Err(e)
            }
            Err(_) => {
                drop(tx);
                join_bounded(thread, std::time::Duration::from_millis(150));
                Err(PlatformError::Failed("MF 解码线程初始化超时或未就绪".to_owned()))
            }
        }
    }
}

impl VideoDecoder for MfH264Decoder {
    fn decode(&mut self, annex_b: &[u8]) -> Result<Option<ScreenFrame>, PlatformError> {
        if annex_b.is_empty() {
            return Ok(None);
        }
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| PlatformError::Failed("MF 解码器已关闭".to_owned()))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(DecodeCmd {
            annex_b: annex_b.to_vec(),
            reply: reply_tx,
        })
        .map_err(|_| PlatformError::Failed("MF 解码线程已退出".to_owned()))?;
        reply_rx
            .recv_timeout(MF_OP_TIMEOUT)
            .map_err(|_| PlatformError::Failed("MF 解码线程响应超时或已退出".to_owned()))?
    }
}

impl Drop for MfH264Decoder {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            join_bounded(t, std::time::Duration::from_millis(150));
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
    PlatformError::Failed(format!("Media Foundation 失败（{what}: 0x{:08X}）", hr as u32))
}
