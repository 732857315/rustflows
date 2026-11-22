/*
 * RustFlows iOS 入口（C ABI）。实现见 apps/rustflows/src/ffi.rs。
 */
#ifndef RUSTFLOWS_H
#define RUSTFLOWS_H

#ifdef __cplusplus
extern "C" {
#endif

/* 启动统一 UI：创建窗口并运行 UIKit 事件循环。必须在主线程调用，不返回。 */
void rustflows_ios_main(void);

#ifdef __cplusplus
}
#endif

#endif /* RUSTFLOWS_H */
