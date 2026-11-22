/*
 * RustFlows C ABI（iOS App 外壳使用）。实现见 apps/rustflows/src/ffi.rs。
 *
 * 所有返回的字符串均为 UTF-8，以 NUL 结尾，必须用 rustflows_string_free 释放；
 * 失败时返回 NULL。
 */
#ifndef RUSTFLOWS_H
#define RUSTFLOWS_H

#ifdef __cplusplus
extern "C" {
#endif

/* 构建信息：平台、架构、已编译角色、平台能力。 */
char *rustflows_info(void);

/* 在本设备上运行协议核心自检并返回报告。 */
char *rustflows_selftest(void);

/* 释放上述函数返回的字符串。NULL 被忽略。 */
void rustflows_string_free(char *s);

#ifdef __cplusplus
}
#endif

#endif /* RUSTFLOWS_H */
