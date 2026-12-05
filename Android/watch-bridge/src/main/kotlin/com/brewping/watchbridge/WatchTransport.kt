package com.brewping.watchbridge

/**
 * 手表传输的抽象。P1 提供两种实现：
 *  - [WearEngineTransport]：真机路径（未编译，依赖华为 SDK）
 *  - [MockTransport]：单元测试与无设备环境
 *
 * 约束：实现方只负责"把一帧字节送到对端 / 收到一帧字节"，
 * 不做分片、不做重试、不做业务判断 —— 那些在 [HuaweiWatchBridge] 里。
 */
interface WatchTransport {
    fun start()
    fun stop()
    /** 发送一帧（已按对端上限切好）。失败通过 [Listener.onError] 回报。 */
    fun send(frame: ByteArray)
    fun isReady(): Boolean

    interface Listener {
        fun onFrame(bytes: ByteArray)
        fun onState(state: ConnectionState)
        fun onError(code: String, message: String)
    }
}

enum class ConnectionState {
    /** 未开始 / 已停止 */
    IDLE,
    /** 正在建立（蓝牙或应用通道） */
    CONNECTING,
    /** 可收发 */
    READY,
    /** 曾连上，现断开；bridge 应进入重同步 */
    DISCONNECTED,
    /** 对端应用未安装 */
    PEER_NOT_INSTALLED,
    /** 权限未授予 / 未授权 */
    UNAUTHORIZED,
}

/**
 * 空实现：用于单测与无华为设备时的端到端演练。
 * 生产代码不得默认使用它 —— P1 报告里明确标注"Mock 通过 ≠ 真机通过"。
 */
class MockTransport(private val listener: Listener) : WatchTransport {
    private var ready = false
    val sent = mutableListOf<ByteArray>()

    override fun start() {
        ready = true
        listener.onState(ConnectionState.READY)
    }

    override fun stop() {
        ready = false
        listener.onState(ConnectionState.IDLE)
    }

    override fun send(frame: ByteArray) {
        sent += frame
    }

    override fun isReady(): Boolean = ready

    /** 模拟手表发来一帧 */
    fun deliver(frame: ByteArray) = listener.onFrame(frame)
}
