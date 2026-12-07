package com.brewping.watchbridge

/**
 * Wear Engine 传输层 —— P1 只留骨架，不伪造 SDK 调用。
 *
 * 阻塞项（P1 报告 F 节已列）：
 *  1. 本机无 Huawei Wear Engine SDK（需 AGC 申请通过后从官方下载）；
 *  2. 无华为真机，无法联调；
 *  3. 无 JDK / Android SDK，本模块尚未编译。
 *
 * 接 SDK 时按以下顺序落地（官方文档口径，P0 已核）：
 *  1. AGC 申请「设备基础信息」+「消息通知」权限，module.json5 配 client_id；
 *  2. 集成 SDK，取 DeviceClient 列已配对设备；
 *  3. 取 P2pClient，registerMessageReceiver / registerFileReceiver；
 *  4. sendMessage 单帧 ≤4096B（下行）/ 上行 ≤1024B —— 分片已在 [Chunking] 处理；
 *  5. 连接态用 DeviceClient 的状态订阅，映射到 [ConnectionState]。
 *
 * 说明：本类不声明任何 com.huawei.* 符号，避免在未装 SDK 的机器上编译失败。
 * SDK 到位后在此类内补 import 与实现，[HuaweiWatchBridge] 无需改动。
 */
class WearEngineTransport(
    private val listener: WatchTransport.Listener,
) : WatchTransport {

    @Volatile
    private var state: ConnectionState = ConnectionState.IDLE

    override fun start() {
        state = ConnectionState.UNAUTHORIZED
        listener.onState(state)
        listener.onError(
            "SDK_NOT_INTEGRATED",
            "Wear Engine SDK 未接入：需 AGC 权限审批 + 官方 SDK + 真机",
        )
    }

    override fun stop() {
        state = ConnectionState.IDLE
        listener.onState(state)
    }

    override fun send(frame: ByteArray) {
        // SDK 到位后：p2pClient.sendMessage(deviceId, appParam, message)
        listener.onError("SDK_NOT_INTEGRATED", "send() 未实现，帧长度=${frame.size}")
    }

    override fun isReady(): Boolean = state == ConnectionState.READY
}
