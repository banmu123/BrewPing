// BrewPing Huawei Watch Bridge（P1 探针模块）
//
// ⚠️ 本模块**未**加入 Android/settings.gradle.kts：
//    它依赖 Huawei Wear Engine SDK，而 SDK 需 AGC 权限审批后下载。
//    现在 include 会让任何未装 SDK 的机器 sync 失败，等于破坏现有 Android 构建。
//    P2 拿到 SDK 后：settings.gradle.kts 加一行 include(":watch-bridge") 即可。
//
// 本机无 JDK / Android SDK，故本模块**未编译**（P1 报告 D/F 节如实标注）。

plugins {
    id("com.android.library")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "com.brewping.watchbridge"
    compileSdk = 36

    defaultConfig {
        minSdk = 26
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

dependencies {
    // 复用现有 :core 的鉴权与 HTTP 出口；DesktopGateway 的实现放在 :app，避免 :core 反向依赖
    implementation(project(":core"))
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.1")

    // ---- 下面一行在拿到 SDK 后启用（版本以 AGC 下载页为准）----
    // implementation("com.huawei.hms:wearengine:6.1.1.300")

    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20240303")
}
