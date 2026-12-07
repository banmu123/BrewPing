// swift-tools-version:5.9
import PackageDescription

let package = Package(
    name: "BrewPing",
    platforms: [
        .macOS(.v13)
    ],
    targets: [
        // 共享核心库：Protocol / Agents / App / PTY / Session
        // Desktop 和 CLI 两个 executable 都依赖它，不重复实现。
        .target(
            name: "BrewPingCore",
            path: "Sources",
            // 🚨 必须排除 BrewPingwinDesktop：它是 Tauri/Rust + TS 工程，不是 Swift 源码。
            //    一旦本机跑过 `cargo build`，`src-tauri/target/` 里会出现构建产物里的
            //    `.c` 文件（ring / objc2-exception-helper 的 flag_check.c），SwiftPM 会把
            //    Sources 判定为「混合语言 target」并直接失败：
            //      error: target at '.../Sources' contains mixed language source files
            //    表现为 `swift build` / `swift test` 连规划阶段都过不去（CI 干净检出不会触发）。
            exclude: ["BrewPing", "BrewPingDesktop", "BrewPingwinDesktop"]
        ),
        // 现有 CLI（brewping start/status/send/stop/attach）
        .executableTarget(
            name: "BrewPing",
            dependencies: ["BrewPingCore"],
            path: "Sources/BrewPing"
        ),
        // Phase 4A: macOS Menu Bar Desktop Receiver
        .executableTarget(
            name: "BrewPingDesktop",
            dependencies: ["BrewPingCore"],
            path: "Sources/BrewPingDesktop"
        ),
        // 「厂商原生配置」四模块的不变量测试（对齐 Windows 的 cargo test）。
        // 🚨 只依赖 BrewPingCore，**不要**依赖 BrewPingDesktop —— 后者链 SwiftUI App，
        //    swift test 会去启动 GUI。
        .testTarget(
            name: "BrewPingCoreTests",
            dependencies: ["BrewPingCore"],
            path: "Tests/BrewPingCoreTests"
        )
    ]
)
