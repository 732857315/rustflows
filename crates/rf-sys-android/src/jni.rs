//! Android / Meta Quest / PICO 最小纯 C JNI 桥接（零外部依赖、零 Java 代码）：
//!
//! - 打开系统浏览器（Chrome / Quest Browser / PICO Browser）完成 Git 平台一键登录；
//! - 读写系统剪贴板（ClipboardManager），实现手机/头显与电脑之间同步复制粘贴与剪贴板一键登录；
//! - 唤起/收起系统虚拟软键盘（InputMethodManager）。

#![cfg(target_os = "android")]

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use rf_platform_api::PlatformError;

pub(crate) type JObject = *mut c_void;
pub(crate) type JClass = *mut c_void;
type JString = *mut c_void;
pub(crate) type JMethodID = *mut c_void;
type JBoolean = u8;
pub(crate) type JInt = i32;

const JNI_OK: JInt = 0;
const JNI_ABORT: JInt = 2;
const JNI_VERSION_1_6: JInt = 0x0001_0006;
const FLAG_ACTIVITY_NEW_TASK: JInt = 0x1000_0000;

/// JNIInvokeInterface 函数表（按 Android NDK `jni.h` 标准槽位布局）。
#[repr(C)]
struct JniInvokeInterface {
    _reserved0: *mut c_void,
    _reserved1: *mut c_void,
    _reserved2: *mut c_void,
    _destroy_java_vm: *mut c_void,
    attach_current_thread:
        unsafe extern "C" fn(*mut JavaVM, *mut *mut JniEnv, *mut c_void) -> JInt,
    detach_current_thread: unsafe extern "C" fn(*mut JavaVM) -> JInt,
    get_env: unsafe extern "C" fn(*mut JavaVM, *mut *mut c_void, JInt) -> JInt,
}

#[repr(C)]
struct JavaVM {
    functions: *const JniInvokeInterface,
}

/// JNINativeInterface 槽位偏移（按标准 JNI 1.6 规范，每槽位 1 指针）。
#[repr(C)]
struct JniEnv {
    functions: *const *const c_void,
}

const IDX_FIND_CLASS: usize = 6;
const IDX_EXCEPTION_CHECK: usize = 228;
const IDX_NEW_DIRECT_BYTE_BUFFER: usize = 229;
const IDX_GET_DIRECT_BUFFER_ADDRESS: usize = 230;
const IDX_GET_DIRECT_BUFFER_CAPACITY: usize = 231;
const IDX_EXCEPTION_CLEAR: usize = 17;
const IDX_DELETE_LOCAL_REF: usize = 23;
const IDX_NEW_OBJECT_A: usize = 30;
const IDX_GET_OBJECT_CLASS: usize = 31;
const IDX_GET_METHOD_ID: usize = 33;
const IDX_CALL_OBJECT_METHOD_A: usize = 36;
const IDX_CALL_INT_METHOD_A: usize = 51;
const IDX_CALL_VOID_METHOD_A: usize = 63;
const IDX_GET_STATIC_METHOD_ID: usize = 113;
const IDX_CALL_STATIC_OBJECT_METHOD_A: usize = 116;
const IDX_CALL_STATIC_BOOLEAN_METHOD_A: usize = 119;
const IDX_CALL_STATIC_INT_METHOD_A: usize = 131;
const IDX_CALL_STATIC_VOID_METHOD_A: usize = 143;
const IDX_NEW_STRING: usize = 163;
const IDX_GET_STRING_LENGTH: usize = 164;
const IDX_GET_STRING_CHARS: usize = 165;
const IDX_RELEASE_STRING_CHARS: usize = 166;
const IDX_GET_ARRAY_LENGTH: usize = 171;
const IDX_GET_OBJECT_ARRAY_ELEMENT: usize = 173;
const IDX_NEW_BYTE_ARRAY: usize = 176;
const IDX_NEW_INT_ARRAY: usize = 179;
const IDX_GET_BYTE_ARRAY_ELEMENTS: usize = 184;
const IDX_GET_SHORT_ARRAY_ELEMENTS: usize = 186;
const IDX_RELEASE_BYTE_ARRAY_ELEMENTS: usize = 192;
const IDX_RELEASE_SHORT_ARRAY_ELEMENTS: usize = 194;
const IDX_SET_BYTE_ARRAY_REGION: usize = 208;
const IDX_SET_INT_ARRAY_REGION: usize = 211;

#[repr(C)]
#[derive(Copy, Clone)]
pub(crate) union JValue {
    z: JBoolean,
    l: JObject,
    i: JInt,
    f: f32,
    _pad: u64,
}

impl JValue {
    pub(crate) fn bool(z: bool) -> Self {
        Self { z: u8::from(z) }
    }
    pub(crate) fn obj(l: JObject) -> Self {
        Self { l }
    }
    pub(crate) fn int(i: JInt) -> Self {
        Self { i }
    }
    pub(crate) fn float(f: f32) -> Self {
        Self { f }
    }
}

static JAVA_VM: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ACTIVITY: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static CLIPBOARD_CACHE: Mutex<Option<String>> = Mutex::new(None);
static CLIPBOARD_GEN: AtomicU64 = AtomicU64::new(0);
static LAST_JAVA_CLIP_GEN: AtomicU64 = AtomicU64::new(0);

/// 由 `android_main` 在应用启动时注册 `JavaVM *` 与 NativeActivity `jobject`。
pub fn init_android_app(vm: *mut c_void, activity: *mut c_void) {
    JAVA_VM.store(vm, Ordering::SeqCst);
    ACTIVITY.store(activity, Ordering::SeqCst);
    crate::host::ensure_jni_linked();
}

/// 在 `android_main` 开启新 Activity 会话代际时绑定 `JavaVM *` / `Activity`，并清理旧会话残留队列。
pub fn begin_android_session(vm: *mut c_void, activity: *mut c_void) -> u64 {
    let session_gen = crate::host::lifecycle_begin_session();
    crate::host::clear_session_state();
    JAVA_VM.store(vm, Ordering::SeqCst);
    ACTIVITY.store(activity, Ordering::SeqCst);
    crate::host::ensure_jni_linked();
    session_gen
}

/// 在 `android_main` 退出前原子解绑旧 Activity 指针（仅当仍指向本实例时清零，绝不误伤重建后的新实例），
/// 并释放会话唤醒器与输入队列，确保 `NativeActivity.unloadNativeCode` 毫秒级返回无 ANR。
pub fn end_android_session(session_gen: u64, activity: *mut c_void) {
    let _ = ACTIVITY.compare_exchange(
        activity,
        std::ptr::null_mut(),
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    crate::host::clear_session_state();
    crate::host::lifecycle_finish_session(session_gen);
}

pub(crate) struct EnvGuard {
    vm: *mut JavaVM,
    env: *mut JniEnv,
    detach: bool,
}

impl EnvGuard {
    pub(crate) unsafe fn from_raw(raw_env: *mut c_void) -> Option<Self> {
        let env = raw_env.cast::<JniEnv>();
        if env.is_null() {
            return None;
        }
        // SAFETY: 调用方保证 raw_env 为当前线程有效的 JNIEnv 指针。
        let funcs = unsafe { (*env).functions };
        if funcs.is_null() {
            return None;
        }
        Some(Self {
            vm: std::ptr::null_mut(),
            env,
            detach: false,
        })
    }

    pub(crate) fn attach() -> Option<(Self, JObject)> {
        let vm = JAVA_VM.load(Ordering::SeqCst).cast::<JavaVM>();
        let act = ACTIVITY.load(Ordering::SeqCst);
        if vm.is_null() || act.is_null() {
            return None;
        }
        // SAFETY: vm 由 NativeActivity 传入并在整个进程生命周期内有效。
        let funcs = unsafe { (*vm).functions };
        if funcs.is_null() {
            return None;
        }
        let mut env_void: *mut c_void = std::ptr::null_mut();
        // SAFETY: funcs 来自非空 JavaVM 函数表。
        let get_env = unsafe { (*funcs).get_env };
        // SAFETY: 按 JNI 规范调用 GetEnv 查询当前线程是否已附加。
        let rc = unsafe { get_env(vm, &mut env_void, JNI_VERSION_1_6) };
        if rc == JNI_OK && !env_void.is_null() {
            return Some((
                Self {
                    vm,
                    env: env_void.cast(),
                    detach: false,
                },
                act,
            ));
        }
        let mut env: *mut JniEnv = std::ptr::null_mut();
        // SAFETY: funcs 来自非空 JavaVM 函数表。
        let attach = unsafe { (*funcs).attach_current_thread };
        // SAFETY: 当前线程尚未附加到 JVM，通过 AttachCurrentThread 临时附加并在 Drop 时分离。
        let rc = unsafe { attach(vm, &mut env, std::ptr::null_mut()) };
        if rc == JNI_OK && !env.is_null() {
            Some((
                Self {
                    vm,
                    env,
                    detach: true,
                },
                act,
            ))
        } else {
            None
        }
    }

    unsafe fn fn_ptr<T: Copy>(&self, idx: usize) -> T {
        // SAFETY: 调用方保证 self.env 有效且 idx 对应标准 JNI 1.6 函数表槽位及正确签名。
        let table = unsafe { (*self.env).functions };
        // SAFETY: 偏移 idx 在 JNI 函数表范围内。
        let slot_ptr = unsafe { table.add(idx) };
        // SAFETY: slot_ptr 指向有效的 JNI 函数表槽位。
        let slot = unsafe { *slot_ptr };
        // SAFETY: 将标准 JNI 函数指针转换为对应 extern "C" 函数类型。
        unsafe { std::mem::transmute_copy(&slot) }
    }

    fn clear_exception(&self) -> bool {
        // SAFETY: ExceptionCheck 槽位签名固定为 fn(*mut JniEnv) -> JBoolean。
        let check: unsafe extern "C" fn(*mut JniEnv) -> JBoolean =
            unsafe { self.fn_ptr(IDX_EXCEPTION_CHECK) };
        // SAFETY: self.env 有效。
        if unsafe { check(self.env) } != 0 {
            // SAFETY: ExceptionClear 槽位签名固定为 fn(*mut JniEnv)。
            let clear: unsafe extern "C" fn(*mut JniEnv) =
                unsafe { self.fn_ptr(IDX_EXCEPTION_CLEAR) };
            // SAFETY: 清理挂起异常避免后续 JNI 调用中止。
            unsafe { clear(self.env) };
            return true;
        }
        false
    }

    pub(crate) fn delete_local(&self, obj: JObject) {
        if obj.is_null() {
            return;
        }
        // SAFETY: DeleteLocalRef 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JObject) =
            unsafe { self.fn_ptr(IDX_DELETE_LOCAL_REF) };
        // SAFETY: obj 为本线程创建的非空局部引用。
        unsafe { f(self.env, obj) };
    }

    fn find_class(&self, name: &CStr) -> Option<JClass> {
        // SAFETY: FindClass 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, *const c_char) -> JClass =
            unsafe { self.fn_ptr(IDX_FIND_CLASS) };
        // SAFETY: name 为合法 NUL 结尾类名。
        let cls = unsafe { f(self.env, name.as_ptr()) };
        if self.clear_exception() || cls.is_null() {
            None
        } else {
            Some(cls)
        }
    }

    fn object_class(&self, obj: JObject) -> Option<JClass> {
        // SAFETY: GetObjectClass 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JObject) -> JClass =
            unsafe { self.fn_ptr(IDX_GET_OBJECT_CLASS) };
        // SAFETY: obj 非空。
        let cls = unsafe { f(self.env, obj) };
        if self.clear_exception() || cls.is_null() {
            None
        } else {
            Some(cls)
        }
    }

    fn method_id(&self, cls: JClass, name: &CStr, sig: &CStr) -> Option<JMethodID> {
        // SAFETY: GetMethodID 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JClass, *const c_char, *const c_char) -> JMethodID =
            unsafe { self.fn_ptr(IDX_GET_METHOD_ID) };
        // SAFETY: cls 有效，name/sig 为合法 NUL 结尾字符串。
        let mid = unsafe { f(self.env, cls, name.as_ptr(), sig.as_ptr()) };
        if self.clear_exception() || mid.is_null() {
            None
        } else {
            Some(mid)
        }
    }

    pub(crate) fn static_method_id(&self, cls: JClass, name: &CStr, sig: &CStr) -> Option<JMethodID> {
        // SAFETY: GetStaticMethodID 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JClass, *const c_char, *const c_char) -> JMethodID =
            unsafe { self.fn_ptr(IDX_GET_STATIC_METHOD_ID) };
        // SAFETY: cls 有效，name/sig 为合法 NUL 结尾字符串。
        let mid = unsafe { f(self.env, cls, name.as_ptr(), sig.as_ptr()) };
        if self.clear_exception() || mid.is_null() {
            None
        } else {
            Some(mid)
        }
    }

    pub(crate) fn new_string(&self, s: &str) -> Option<JString> {
        // JNI 的 Modified UTF-8 与 Rust 的 UTF-8 在 NUL 和补充平面字符上不同。
        // NewString 按 UTF-16 码元数读取，不要求字符串以 NUL 结尾。
        let units: Vec<u16> = s.encode_utf16().collect();
        let len = JInt::try_from(units.len()).ok()?;
        // SAFETY: NewString 槽位签名固定。
        let new: unsafe extern "C" fn(*mut JniEnv, *const u16, JInt) -> JString =
            unsafe { self.fn_ptr(IDX_NEW_STRING) };
        // SAFETY: units 在调用期间有效，len 是精确的 jchar 数。
        let js = unsafe { new(self.env, units.as_ptr(), len) };
        if self.clear_exception() || js.is_null() {
            None
        } else {
            Some(js)
        }
    }

    pub(crate) fn read_string(&self, js: JString) -> Option<String> {
        if js.is_null() {
            return None;
        }
        // SAFETY: GetStringLength 槽位签名固定。
        let length: unsafe extern "C" fn(*mut JniEnv, JString) -> JInt =
            unsafe { self.fn_ptr(IDX_GET_STRING_LENGTH) };
        // SAFETY: js 为非空 Java String 引用。
        let len = unsafe { length(self.env, js) };
        if self.clear_exception() || len < 0 {
            return None;
        }
        if len == 0 {
            return Some(String::new());
        }
        let len = len as usize;
        if len > isize::MAX as usize / size_of::<u16>() {
            return None;
        }
        // SAFETY: GetStringChars 槽位签名固定。
        let get: unsafe extern "C" fn(*mut JniEnv, JString, *mut JBoolean) -> *const u16 =
            unsafe { self.fn_ptr(IDX_GET_STRING_CHARS) };
        // SAFETY: ReleaseStringChars 槽位签名固定。
        let rel: unsafe extern "C" fn(*mut JniEnv, JString, *const u16) =
            unsafe { self.fn_ptr(IDX_RELEASE_STRING_CHARS) };
        // SAFETY: js 为有效 Java String 引用，允许忽略 isCopy。
        let ptr = unsafe { get(self.env, js, std::ptr::null_mut()) };
        if ptr.is_null() {
            self.clear_exception();
            return None;
        }
        // SAFETY: 同一个不可变字符串在释放前提供 len 个连续的 UTF-16 码元。
        let units = unsafe { std::slice::from_raw_parts(ptr, len) };
        let out = String::from_utf16_lossy(units);
        // SAFETY: 与上方 GetStringChars 成对释放。
        unsafe { rel(self.env, js, ptr) };
        Some(out)
    }

    fn new_object(&self, cls: JClass, mid: JMethodID, args: &[JValue]) -> Option<JObject> {
        // SAFETY: NewObjectA 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JClass, JMethodID, *const JValue) -> JObject =
            unsafe { self.fn_ptr(IDX_NEW_OBJECT_A) };
        // SAFETY: cls/mid/args 匹配构造方法签名。
        let obj = unsafe { f(self.env, cls, mid, args.as_ptr()) };
        if self.clear_exception() || obj.is_null() {
            None
        } else {
            Some(obj)
        }
    }

    fn call_obj(&self, obj: JObject, mid: JMethodID, args: &[JValue]) -> Option<JObject> {
        // SAFETY: CallObjectMethodA 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JObject, JMethodID, *const JValue) -> JObject =
            unsafe { self.fn_ptr(IDX_CALL_OBJECT_METHOD_A) };
        // SAFETY: obj/mid/args 匹配目标实例方法签名。
        let ret = unsafe { f(self.env, obj, mid, args.as_ptr()) };
        if self.clear_exception() || ret.is_null() {
            None
        } else {
            Some(ret)
        }
    }

    fn call_int(&self, obj: JObject, mid: JMethodID, args: &[JValue]) -> Option<JInt> {
        // SAFETY: CallIntMethodA 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JObject, JMethodID, *const JValue) -> JInt =
            unsafe { self.fn_ptr(IDX_CALL_INT_METHOD_A) };
        // SAFETY: obj/mid/args 匹配目标实例方法签名。
        let ret = unsafe { f(self.env, obj, mid, args.as_ptr()) };
        if self.clear_exception() {
            None
        } else {
            Some(ret)
        }
    }

    fn call_void(&self, obj: JObject, mid: JMethodID, args: &[JValue]) -> bool {
        // SAFETY: CallVoidMethodA 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JObject, JMethodID, *const JValue) =
            unsafe { self.fn_ptr(IDX_CALL_VOID_METHOD_A) };
        // SAFETY: obj/mid/args 匹配目标实例方法签名。
        unsafe { f(self.env, obj, mid, args.as_ptr()) };
        !self.clear_exception()
    }

    pub(crate) fn call_static_obj(
        &self,
        cls: JClass,
        mid: JMethodID,
        args: &[JValue],
    ) -> Option<JObject> {
        // SAFETY: CallStaticObjectMethodA 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JClass, JMethodID, *const JValue) -> JObject =
            unsafe { self.fn_ptr(IDX_CALL_STATIC_OBJECT_METHOD_A) };
        // SAFETY: cls/mid/args 匹配目标静态方法签名。
        let ret = unsafe { f(self.env, cls, mid, args.as_ptr()) };
        if self.clear_exception() || ret.is_null() {
            None
        } else {
            Some(ret)
        }
    }

    pub(crate) fn call_static_void(&self, cls: JClass, mid: JMethodID, args: &[JValue]) -> bool {
        // SAFETY: CallStaticVoidMethodA 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JClass, JMethodID, *const JValue) =
            unsafe { self.fn_ptr(IDX_CALL_STATIC_VOID_METHOD_A) };
        // SAFETY: cls/mid/args 匹配目标静态方法签名。
        unsafe { f(self.env, cls, mid, args.as_ptr()) };
        !self.clear_exception()
    }

    pub(crate) fn call_static_bool(&self, cls: JClass, mid: JMethodID, args: &[JValue]) -> bool {
        // SAFETY: CallStaticBooleanMethodA 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JClass, JMethodID, *const JValue) -> JBoolean =
            unsafe { self.fn_ptr(IDX_CALL_STATIC_BOOLEAN_METHOD_A) };
        // SAFETY: cls/mid/args 匹配目标静态方法签名。
        let ret = unsafe { f(self.env, cls, mid, args.as_ptr()) };
        !self.clear_exception() && ret != 0
    }

    pub(crate) fn call_static_int(
        &self,
        cls: JClass,
        mid: JMethodID,
        args: &[JValue],
    ) -> Option<JInt> {
        // SAFETY: CallStaticIntMethodA 槽位签名固定。
        let f: unsafe extern "C" fn(*mut JniEnv, JClass, JMethodID, *const JValue) -> JInt =
            unsafe { self.fn_ptr(IDX_CALL_STATIC_INT_METHOD_A) };
        // SAFETY: cls/mid/args 匹配目标静态方法签名。
        let ret = unsafe { f(self.env, cls, mid, args.as_ptr()) };
        if self.clear_exception() {
            None
        } else {
            Some(ret)
        }
    }

    /// 通过 `activity.getClass().getClassLoader().loadClass(dotted_name)` 加载应用 APK 内的 Java 类。
    /// 原生线程上 `FindClass` 只能看到系统类加载器，无法找到 `dev.rustflows.*`。
    pub(crate) fn load_app_class(&self, act: JObject, dotted_name: &str) -> Option<JClass> {
        let act_cls = self.object_class(act)?;
        let class_cls = self.find_class(c"java/lang/Class");
        let get_cl = class_cls.and_then(|c| {
            let m = self.method_id(c, c"getClassLoader", c"()Ljava/lang/ClassLoader;");
            self.delete_local(c);
            m
        });
        let loader = get_cl.and_then(|m| self.call_obj(act_cls, m, &[]));
        self.delete_local(act_cls);
        let loader = loader?;
        let loader_cls = self.object_class(loader);
        let load_mid = loader_cls.and_then(|c| {
            let m = self.method_id(c, c"loadClass", c"(Ljava/lang/String;)Ljava/lang/Class;");
            self.delete_local(c);
            m
        });
        let cls = if let Some(mid) = load_mid
            && let Some(name_js) = self.new_string(dotted_name)
        {
            let loaded = self.call_obj(loader, mid, &[JValue::obj(name_js)]);
            self.delete_local(name_js);
            loaded
        } else {
            None
        };
        self.delete_local(loader);
        cls
    }

    /// 读取 Java `byte[]` 内容并在 `ReleaseByteArrayElements(..., JNI_ABORT)` 前交给闭包处理。
    pub(crate) unsafe fn with_byte_array(&self, array: JObject, f: impl FnOnce(&[u8])) {
        if array.is_null() {
            return;
        }
        // SAFETY: GetArrayLength 槽位签名固定为 fn(*mut JniEnv, JObject) -> JInt。
        let get_len: unsafe extern "C" fn(*mut JniEnv, JObject) -> JInt =
            unsafe { self.fn_ptr(IDX_GET_ARRAY_LENGTH) };
        // SAFETY: 调用方保证 array 为当前线程有效的非空 jbyteArray。
        let len = unsafe { get_len(self.env, array) };
        if self.clear_exception() || len <= 0 {
            return;
        }
        // SAFETY: GetByteArrayElements 槽位签名固定。
        let get_elems: unsafe extern "C" fn(*mut JniEnv, JObject, *mut JBoolean) -> *mut i8 =
            unsafe { self.fn_ptr(IDX_GET_BYTE_ARRAY_ELEMENTS) };
        // SAFETY: ReleaseByteArrayElements 槽位签名固定。
        let rel_elems: unsafe extern "C" fn(*mut JniEnv, JObject, *mut i8, JInt) =
            unsafe { self.fn_ptr(IDX_RELEASE_BYTE_ARRAY_ELEMENTS) };
        // SAFETY: array 为有效 jbyteArray，isCopy 传空指针。
        let ptr = unsafe { get_elems(self.env, array, std::ptr::null_mut()) };
        if ptr.is_null() {
            self.clear_exception();
            return;
        }
        let byte_len = len as usize;
        // SAFETY: ptr 由 GetByteArrayElements 返回且在 Release 前包含 byte_len 个连续字节，
        // u8 与 i8 尺寸及对齐完全一致。
        let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), byte_len) };
        f(slice);
        // SAFETY: 与上方 GetByteArrayElements 成对调用，使用 JNI_ABORT 避免无意义回拷。
        unsafe { rel_elems(self.env, array, ptr, JNI_ABORT) };
    }

    pub(crate) unsafe fn with_short_array<F: FnOnce(&[i16])>(&self, array: JObject, f: F) {
        if array.is_null() {
            return;
        }
        // SAFETY: GetArrayLength 槽位签名固定。
        let get_len: unsafe extern "C" fn(*mut JniEnv, JObject) -> JInt =
            unsafe { self.fn_ptr(IDX_GET_ARRAY_LENGTH) };
        // SAFETY: array 为有效 jshortArray。
        let len = unsafe { get_len(self.env, array) };
        if self.clear_exception() || len <= 0 {
            return;
        }
        // SAFETY: GetShortArrayElements 槽位签名固定。
        let get_elems: unsafe extern "C" fn(*mut JniEnv, JObject, *mut JBoolean) -> *mut i16 =
            unsafe { self.fn_ptr(IDX_GET_SHORT_ARRAY_ELEMENTS) };
        // SAFETY: ReleaseShortArrayElements 槽位签名固定。
        let rel_elems: unsafe extern "C" fn(*mut JniEnv, JObject, *mut i16, JInt) =
            unsafe { self.fn_ptr(IDX_RELEASE_SHORT_ARRAY_ELEMENTS) };
        // SAFETY: array 为有效 jshortArray，isCopy 传空指针。
        let ptr = unsafe { get_elems(self.env, array, std::ptr::null_mut()) };
        if ptr.is_null() {
            self.clear_exception();
            return;
        }
        // SAFETY: ptr 在 Release 前指向 len 个连续 i16 样本。
        let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        f(slice);
        // SAFETY: 与上方 GetShortArrayElements 成对调用。
        unsafe { rel_elems(self.env, array, ptr, JNI_ABORT) };
    }

    pub(crate) fn new_byte_array(&self, bytes: &[u8]) -> Option<JObject> {
        let len = i32::try_from(bytes.len()).ok()?;
        // SAFETY: NewByteArray 槽位签名固定。
        let alloc: unsafe extern "C" fn(*mut JniEnv, JInt) -> JObject =
            unsafe { self.fn_ptr(IDX_NEW_BYTE_ARRAY) };
        // SAFETY: self.env 有效且 len >= 0。
        let arr = unsafe { alloc(self.env, len) };
        if self.clear_exception() || arr.is_null() {
            return None;
        }
        if !bytes.is_empty() {
            // SAFETY: SetByteArrayRegion 槽位签名固定。
            let set_region: unsafe extern "C" fn(*mut JniEnv, JObject, JInt, JInt, *const i8) =
                unsafe { self.fn_ptr(IDX_SET_BYTE_ARRAY_REGION) };
            // SAFETY: arr 长度为 len，bytes.as_ptr() 包含 len 字节且 u8/i8 布局一致。
            unsafe { set_region(self.env, arr, 0, len, bytes.as_ptr().cast::<i8>()) };
            if self.clear_exception() {
                self.delete_local(arr);
                return None;
            }
        }
        Some(arr)
    }

    pub(crate) fn new_int_array(&self, vals: &[i32]) -> Option<JObject> {
        let len = i32::try_from(vals.len()).ok()?;
        // SAFETY: NewIntArray 槽位签名固定（NDK jni.h #179）。
        let alloc: unsafe extern "C" fn(*mut JniEnv, JInt) -> JObject =
            unsafe { self.fn_ptr(IDX_NEW_INT_ARRAY) };
        // SAFETY: self.env 有效且 len >= 0。
        let arr = unsafe { alloc(self.env, len) };
        if self.clear_exception() || arr.is_null() {
            return None;
        }
        if !vals.is_empty() {
            // SAFETY: SetIntArrayRegion 槽位签名固定（NDK jni.h #211）。
            let set_region: unsafe extern "C" fn(*mut JniEnv, JObject, JInt, JInt, *const JInt) =
                unsafe { self.fn_ptr(IDX_SET_INT_ARRAY_REGION) };
            // SAFETY: arr 长度为 len，vals.as_ptr() 包含 len 个连续 i32。
            unsafe { set_region(self.env, arr, 0, len, vals.as_ptr()) };
            if self.clear_exception() {
                self.delete_local(arr);
                return None;
            }
        }
        Some(arr)
    }

    /// 包装已有内存切片为 Direct `ByteBuffer`（零拷贝传给 Java 同步消费；调用方须确保 `bytes` 在 Java 调用返回前存活且不被修改）。
    pub(crate) unsafe fn new_direct_byte_buffer(&self, bytes: &[u8]) -> Option<JObject> {
        if bytes.is_empty() {
            return None;
        }
        let len = i64::try_from(bytes.len()).ok()?;
        // SAFETY: NewDirectByteBuffer 槽位签名固定（JNI 1.4+ 槽位 229）。
        let f: unsafe extern "C" fn(*mut JniEnv, *mut c_void, i64) -> JObject =
            unsafe { self.fn_ptr(IDX_NEW_DIRECT_BYTE_BUFFER) };
        let addr = bytes.as_ptr() as *mut c_void;
        // SAFETY: 调用方保证 bytes 在同步 JNI 调用期间有效且 Java 端仅作只读复制。
        let buf = unsafe { f(self.env, addr, len) };
        if self.clear_exception() || buf.is_null() {
            None
        } else {
            Some(buf)
        }
    }

    /// 零拷贝读取 Java Direct `ByteBuffer` 的底层原生地址，返回是否成功命中直接缓冲。
    pub(crate) unsafe fn with_direct_buffer<F: FnOnce(&[u8])>(&self, buf: JObject, f: F) -> bool {
        if buf.is_null() {
            return false;
        }
        // SAFETY: GetDirectBufferAddress 槽位签名固定（JNI 1.4+ 槽位 230）。
        let get_addr: unsafe extern "C" fn(*mut JniEnv, JObject) -> *mut c_void =
            unsafe { self.fn_ptr(IDX_GET_DIRECT_BUFFER_ADDRESS) };
        // SAFETY: GetDirectBufferCapacity 槽位签名固定（JNI 1.4+ 槽位 231）。
        let get_cap: unsafe extern "C" fn(*mut JniEnv, JObject) -> i64 =
            unsafe { self.fn_ptr(IDX_GET_DIRECT_BUFFER_CAPACITY) };
        // SAFETY: buf 为 Java 传入的 ByteBuffer 局部引用。
        let ptr = unsafe { get_addr(self.env, buf) };
        if self.clear_exception() || ptr.is_null() {
            return false;
        }
        // SAFETY: buf 为有效直接 ByteBuffer。
        let cap = unsafe { get_cap(self.env, buf) };
        if self.clear_exception() || cap <= 0 {
            return false;
        }
        let Ok(len) = usize::try_from(cap) else {
            return false;
        };
        // SAFETY: ptr 非空且包含 cap 个有效字节，在本次 JNI 回调返回前由 Java Image.close 保持有效。
        let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
        f(slice);
        true
    }

    pub(crate) unsafe fn read_string_array(&self, array: JObject) -> Vec<String> {
        if array.is_null() {
            return Vec::new();
        }
        // SAFETY: GetArrayLength 槽位签名固定。
        let get_len: unsafe extern "C" fn(*mut JniEnv, JObject) -> JInt =
            unsafe { self.fn_ptr(IDX_GET_ARRAY_LENGTH) };
        // SAFETY: GetObjectArrayElement 槽位签名固定。
        let get_elem: unsafe extern "C" fn(*mut JniEnv, JObject, JInt) -> JObject =
            unsafe { self.fn_ptr(IDX_GET_OBJECT_ARRAY_ELEMENT) };
        // SAFETY: array 为有效 jobjectArray（String[]）。
        let len = unsafe { get_len(self.env, array) };
        if self.clear_exception() || len <= 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(len as usize);
        for i in 0..len {
            // SAFETY: 0 <= i < len。
            let obj = unsafe { get_elem(self.env, array, i) };
            if self.clear_exception() || obj.is_null() {
                continue;
            }
            if let Some(s) = self.read_string(obj) {
                out.push(s);
            }
            self.delete_local(obj);
        }
        out
    }

    /// 确保当前线程具备 Android Looper（`ClipboardManager` 需要）。
    fn ensure_looper(&self) {
        let Some(cls) = self.find_class(c"android/os/Looper") else {
            return;
        };
        if let Some(my_mid) = self.static_method_id(cls, c"myLooper", c"()Landroid/os/Looper;") {
            if let Some(existing) = self.call_static_obj(cls, my_mid, &[]) {
                self.delete_local(existing);
            } else if let Some(prep_mid) = self.static_method_id(cls, c"prepare", c"()V") {
                let _ = self.call_static_void(cls, prep_mid, &[]);
            }
        }
        self.delete_local(cls);
    }

    fn system_service(&self, act: JObject, service_name: &str) -> Option<JObject> {
        let act_cls = self.object_class(act)?;
        let mid = self.method_id(
            act_cls,
            c"getSystemService",
            c"(Ljava/lang/String;)Ljava/lang/Object;",
        );
        self.delete_local(act_cls);
        let mid = mid?;
        let name = self.new_string(service_name)?;
        let svc = self.call_obj(act, mid, &[JValue::obj(name)]);
        self.delete_local(name);
        svc
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        if self.detach {
            // SAFETY: 与构造时的 AttachCurrentThread 成对调用。
            let funcs = unsafe { (*self.vm).functions };
            if !funcs.is_null() {
                // SAFETY: funcs 来自有效的 JavaVM 函数表。
                let detach = unsafe { (*funcs).detach_current_thread };
                // SAFETY: 释放本线程的 JVM 附加状态。
                unsafe { detach(self.vm) };
            }
        }
    }
}

/// 在 Android 手机或 Meta Quest / PICO 系统浏览器中打开网址。
pub(crate) fn open_url(url: &str) -> Result<(), PlatformError> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err(PlatformError::Failed("无效的网址".to_owned()));
    }
    let (env, act) = EnvGuard::attach()
        .ok_or_else(|| PlatformError::Failed("Android 运行环境尚未初始化".to_owned()))?;
    let uri_cls = env
        .find_class(c"android/net/Uri")
        .ok_or_else(|| PlatformError::Failed("无法找到 android.net.Uri".to_owned()))?;
    let parse_mid = env
        .static_method_id(uri_cls, c"parse", c"(Ljava/lang/String;)Landroid/net/Uri;")
        .ok_or_else(|| PlatformError::Failed("无法找到 Uri.parse".to_owned()))?;
    let url_js = env
        .new_string(trimmed)
        .ok_or_else(|| PlatformError::Failed("无法构造网址字符串".to_owned()))?;
    let uri = env.call_static_obj(uri_cls, parse_mid, &[JValue::obj(url_js)]);
    env.delete_local(url_js);
    env.delete_local(uri_cls);
    let uri = uri.ok_or_else(|| PlatformError::Failed("无法解析网址".to_owned()))?;

    let intent_cls = env
        .find_class(c"android/content/Intent")
        .ok_or_else(|| PlatformError::Failed("无法找到 Intent".to_owned()))?;
    let ctor = env
        .method_id(
            intent_cls,
            c"<init>",
            c"(Ljava/lang/String;Landroid/net/Uri;)V",
        )
        .ok_or_else(|| PlatformError::Failed("无法找到 Intent 构造函数".to_owned()))?;
    let action_js = env
        .new_string("android.intent.action.VIEW")
        .ok_or_else(|| PlatformError::Failed("无法构造 ACTION_VIEW".to_owned()))?;
    let intent = env.new_object(intent_cls, ctor, &[JValue::obj(action_js), JValue::obj(uri)]);
    env.delete_local(action_js);
    env.delete_local(uri);
    let intent = intent.ok_or_else(|| PlatformError::Failed("无法创建浏览器 Intent".to_owned()))?;

    if let Some(add_flags) = env.method_id(
        intent_cls,
        c"addFlags",
        c"(I)Landroid/content/Intent;",
    ) && let Some(ret) = env.call_obj(intent, add_flags, &[JValue::int(FLAG_ACTIVITY_NEW_TASK)])
    {
        env.delete_local(ret);
    }
    env.delete_local(intent_cls);

    let act_cls = env
        .object_class(act)
        .ok_or_else(|| PlatformError::Failed("无法获取 Activity 类".to_owned()))?;
    let start_mid = env.method_id(act_cls, c"startActivity", c"(Landroid/content/Intent;)V");
    env.delete_local(act_cls);
    let ok = start_mid
        .is_some_and(|m| env.call_void(act, m, &[JValue::obj(intent)]));
    env.delete_local(intent);
    if ok {
        Ok(())
    } else {
        Err(PlatformError::Failed("无法打开系统浏览器".to_owned()))
    }
}

/// 读取 Android / Quest 系统剪贴板纯文本。
/// 仅在 Activity 拥有窗口焦点时读取 `ClipboardManager`，失焦时直接返回缓存，
/// 彻底避免 Android 10–15 / Horizon OS 后台读取被拒刷屏与 Android 12+ 粘贴提示条骚扰。
pub(crate) fn clipboard_text() -> Option<String> {
    if !crate::host::is_window_focused() {
        return CLIPBOARD_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
    }
    let (env, act) = EnvGuard::attach()?;
    env.ensure_looper();
    let cm = env.system_service(act, "clipboard")?;
    let cm_cls = env.object_class(cm)?;
    let get_clip = env.method_id(cm_cls, c"getPrimaryClip", c"()Landroid/content/ClipData;");
    env.delete_local(cm_cls);
    let clip = get_clip.and_then(|m| env.call_obj(cm, m, &[]));
    env.delete_local(cm);
    let clip = match clip {
        Some(c) => c,
        None => {
            return CLIPBOARD_CACHE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
        }
    };
    let clip_cls = env.object_class(clip)?;
    let count_mid = env.method_id(clip_cls, c"getItemCount", c"()I");
    let item_mid = env.method_id(
        clip_cls,
        c"getItemAt",
        c"(I)Landroid/content/ClipData$Item;",
    );
    env.delete_local(clip_cls);
    let count = count_mid.and_then(|m| env.call_int(clip, m, &[])).unwrap_or(0);
    if count <= 0 {
        env.delete_local(clip);
        return None;
    }
    let item = item_mid.and_then(|m| env.call_obj(clip, m, &[JValue::int(0)]));
    env.delete_local(clip);
    let item = item?;
    let item_cls = env.object_class(item)?;
    let coerce_mid = env.method_id(
        item_cls,
        c"coerceToText",
        c"(Landroid/content/Context;)Ljava/lang/CharSequence;",
    );
    env.delete_local(item_cls);
    let seq = coerce_mid.and_then(|m| env.call_obj(item, m, &[JValue::obj(act)]));
    env.delete_local(item);
    let seq = seq?;
    let seq_cls = env.object_class(seq)?;
    let to_str = env.method_id(seq_cls, c"toString", c"()Ljava/lang/String;");
    env.delete_local(seq_cls);
    let js = to_str.and_then(|m| env.call_obj(seq, m, &[]));
    env.delete_local(seq);
    let js = js?;
    let text = env.read_string(js);
    env.delete_local(js);
    if let Some(ref t) = text {
        let mut cache = CLIPBOARD_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.as_deref() != Some(t.as_str()) {
            *cache = Some(t.clone());
            CLIPBOARD_GEN.fetch_add(1, Ordering::Relaxed);
        }
    }
    text
}

/// 写入 Android / Quest 系统剪贴板纯文本。
pub(crate) fn set_clipboard_text(value: &str) -> Result<(), PlatformError> {
    {
        let mut cache = CLIPBOARD_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *cache = Some(value.to_owned());
        CLIPBOARD_GEN.fetch_add(1, Ordering::Relaxed);
    }
    let (env, act) = EnvGuard::attach()
        .ok_or_else(|| PlatformError::Failed("Android 运行环境尚未初始化".to_owned()))?;
    env.ensure_looper();
    let cm = env
        .system_service(act, "clipboard")
        .ok_or_else(|| PlatformError::Failed("无法取得 ClipboardManager".to_owned()))?;
    let clip_cls = env
        .find_class(c"android/content/ClipData")
        .ok_or_else(|| PlatformError::Failed("无法找到 ClipData".to_owned()))?;
    let new_plain = env.static_method_id(
        clip_cls,
        c"newPlainText",
        c"(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;",
    );
    let label_js = env.new_string("RustFlows");
    let text_js = env.new_string(value);
    let clip = match (new_plain, label_js, text_js) {
        (Some(m), Some(l), Some(t)) => {
            let c = env.call_static_obj(clip_cls, m, &[JValue::obj(l), JValue::obj(t)]);
            env.delete_local(l);
            env.delete_local(t);
            c
        }
        (_, l, t) => {
            if let Some(l) = l {
                env.delete_local(l);
            }
            if let Some(t) = t {
                env.delete_local(t);
            }
            None
        }
    };
    env.delete_local(clip_cls);
    let Some(clip) = clip else {
        env.delete_local(cm);
        return Err(PlatformError::Failed("无法创建 ClipData".to_owned()));
    };
    let cm_cls = env.object_class(cm);
    let set_mid = cm_cls.and_then(|c| {
        let m = env.method_id(c, c"setPrimaryClip", c"(Landroid/content/ClipData;)V");
        env.delete_local(c);
        m
    });
    let ok = set_mid.is_some_and(|m| env.call_void(cm, m, &[JValue::obj(clip)]));
    env.delete_local(clip);
    env.delete_local(cm);
    if ok {
        Ok(())
    } else {
        Err(PlatformError::Failed("写入 Android 剪贴板失败".to_owned()))
    }
}

pub(crate) fn clipboard_change_count() -> Option<u64> {
    if JAVA_VM.load(Ordering::SeqCst).is_null() {
        return None;
    }
    // 使用 RustFlowsActivity 的 OnPrimaryClipChangedListener 计数器检测变化，
    // 无需轮询 getPrimaryClip()，杜绝 Android 10+ 后台拒绝报错与 Android 12+ 重复弹出「已粘贴」提示条。
    if crate::host::is_window_focused()
        && let Some(java_gen) = crate::host::clipboard_gen()
    {
        let prev = LAST_JAVA_CLIP_GEN.swap(java_gen, Ordering::Relaxed);
        if prev != 0 && prev != java_gen {
            CLIPBOARD_GEN.fetch_add(1, Ordering::Relaxed);
        }
    }
    Some(CLIPBOARD_GEN.load(Ordering::Relaxed))
}

/// 唤起或隐藏 Android / Meta Quest 虚拟软键盘。
/// 委托给 `RustFlowsActivity.setSoftKeyboard(visible)` 在 Android UI 线程聚焦隐藏的
/// `ImeBridgeView`（`onCheckIsTextEditor() = true` + 完整 `InputConnection`），
/// 解决 Android 12–15 与 Meta Quest 3（Horizon OS）下 NativeActivity 无法弹出软键盘及无法输入中文的问题。
pub(crate) fn set_soft_keyboard(visible: bool) {
    crate::host::set_soft_keyboard(visible);
}

/// 读取 Android / Meta Quest 当前 Wi-Fi 系统代理（`java.lang.System.getProperty`）。
pub(crate) fn system_http_proxy() -> Option<String> {
    let (env, _) = EnvGuard::attach()?;
    let sys_cls = env.find_class(c"java/lang/System")?;
    let Some(mid) = env.static_method_id(
        sys_cls,
        c"getProperty",
        c"(Ljava/lang/String;)Ljava/lang/String;",
    ) else {
        env.delete_local(sys_cls);
        return None;
    };
    let read_prop = |key: &str| -> Option<String> {
        let key_js = env.new_string(key)?;
        let val = env.call_static_obj(sys_cls, mid, &[JValue::obj(key_js)]);
        env.delete_local(key_js);
        let val_js = val?;
        let text = env.read_string(val_js);
        env.delete_local(val_js);
        text.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
    };
    let mut found = None;
    for (hk, pk) in [
        ("https.proxyHost", "https.proxyPort"),
        ("http.proxyHost", "http.proxyPort"),
    ] {
        if let (Some(host), Some(port_s)) = (read_prop(hk), read_prop(pk))
            && let Ok(port) = port_s.parse::<u16>()
            && port > 0
        {
            let clean = host.trim_matches(['[', ']']);
            if !clean.is_empty() && !clean.contains(char::is_whitespace) {
                found = Some(if clean.contains(':') {
                    format!("http://[{clean}]:{port}")
                } else {
                    format!("http://{clean}:{port}")
                });
                break;
            }
        }
    }
    env.delete_local(sys_cls);
    found
}
