// RustFlows iOS 外壳：只负责调用 RustFlows.xcframework 并显示其返回的文本，不包含产品逻辑。
// C ABI 见 rustflows.h；模块名 RustFlowsCore 由 xcframework 中的 module.modulemap 提供。

import RustFlowsCore
import SwiftUI

@main
struct RustFlowsApp: App {
    var body: some Scene {
        WindowGroup {
            ContentView()
        }
    }
}

struct ContentView: View {
    private let report = takeString(rustflows_info()) + "\n\n" + takeString(rustflows_selftest())

    var body: some View {
        ScrollView {
            Text(report)
                .font(.system(.body, design: .monospaced))
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding()
        }
    }
}

/// 取得 Rust 返回的字符串并释放。
private func takeString(_ pointer: UnsafeMutablePointer<CChar>?) -> String {
    guard let pointer else { return "（无数据）" }
    defer { rustflows_string_free(pointer) }
    return String(cString: pointer)
}
