// RustFlows iOS 外壳：只调用 Rust 入口。窗口、事件循环和界面都由统一 UI（rf-ui）创建，
// 与桌面版共用同一套代码。rustflows_ios_main 内部启动 UIApplicationMain，不返回。
#include "rustflows.h"

int main(int argc, char *argv[]) {
    (void)argc;
    (void)argv;
    rustflows_ios_main();
    return 0;
}
