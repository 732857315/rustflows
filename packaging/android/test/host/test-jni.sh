#!/bin/bash
# Host JVM + rustc. Does not require an emulator or alter an Android installation.
set -eu
root=$(cd "$(dirname "$0")/../../../.." && pwd)
source_file="$root/crates/rf-sys-android/src/jni.rs"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/rf-jni.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
# Reuse production JNI functions on the host. Only remove the Android cfg guard.
sed '/^#!\[cfg(target_os = "android")\]/d' "$source_file" > "$tmp/jni.rs"
cat > "$tmp/probe.rs" <<'RS'
#![allow(dead_code)]
use std::ffi::c_void;
extern crate self as rf_platform_api;
enum PlatformError { Failed(String) }
mod host {
    pub fn ensure_jni_linked() {}
    pub fn lifecycle_begin_session() -> u64 { 1 }
    pub fn clear_session_state() {}
    pub fn lifecycle_finish_session(_: u64) {}
    pub fn is_window_focused() -> bool { false }
    pub fn clipboard_gen() -> Option<u64> { None }
    pub fn set_soft_keyboard(_: bool) {}
}
mod jni;
#[unsafe(no_mangle)]
unsafe extern "system" fn Java_StringsProbe_roundtrip(
    env: *mut c_void, _: *mut c_void, s: *mut c_void
) -> *mut c_void {
    // SAFETY: the JVM passed its current JNIEnv pointer to this native method.
    let guard = unsafe { jni::EnvGuard::from_raw(env) }.unwrap();
    guard.read_string(s).and_then(|text| guard.new_string(&text)).unwrap_or_default()
}
RS
cat > "$tmp/StringsProbe.java" <<'JAVA'
public class StringsProbe {
    static native String roundtrip(String s);
    public static void main(String[] args) {
        System.load(args[0]);
        String[] tests = {"","RustFlows","中文é","😀","𠀀","a\0b","👩‍💻","/照片/𠀀😀.txt","X\0中😀Y","a😀".repeat(9000)};
        int failures=0;
        for (int i=0; i<tests.length; i++) {
            if (!tests[i].equals(roundtrip(tests[i]))) {
                System.err.println("roundtrip failed at input " + i);
                failures++;
            }
        }
        if (roundtrip(null) != null || !"\ufffd".equals(roundtrip("\uD800"))) failures++;
        if (failures>0) throw new AssertionError(failures + " failures");
        System.out.println("12 JNI conversion assertions passed");
    }
}
JAVA
rustc --edition=2024 --crate-type=cdylib "$tmp/probe.rs" -o "$tmp/rustprobe.so"
"$JAVA_HOME/bin/javac" --release 11 -encoding UTF-8 -d "$tmp" "$tmp/StringsProbe.java"
"$JAVA_HOME/bin/java" -Xcheck:jni -cp "$tmp" StringsProbe "$tmp/rustprobe.so"
