package com.brewping.watchbridge

import org.json.JSONObject

/**
 * 手表 ↔ 手机之间的信封。字段名与 HarmonyOS/shared/protocol/protocol.js 一致。
 *
 * 出桥之后这个信封不存在：桥把 payload 翻成现有 Desktop HTTP 请求，
 * Desktop 完全不知道手表的存在。
 */
data class WatchEnvelope(
    val protocolVersion: Int = PROTOCOL_VERSION,
    val messageId: String,
    val requestId: String? = null,
    val deviceId: String = "watch",
    val type: String,
    val timestamp: Long = System.currentTimeMillis(),
    val sequence: Int = 0,
    val payload: JSONObject = JSONObject(),
) {
    fun toJson(): JSONObject = JSONObject().apply {
        put("protocolVersion", protocolVersion)
        put("messageId", messageId)
        put("requestId", requestId ?: JSONObject.NULL)
        put("deviceId", deviceId)
        put("type", type)
        put("timestamp", timestamp)
        put("sequence", sequence)
        put("payload", payload)
    }

    companion object {
        const val PROTOCOL_VERSION = 1

        /** 下行 4096B / 上行 1024B（Wear Engine 官方限制，见 P0 报告 §4.1） */
        const val LIMIT_DOWN = 4096
        const val LIMIT_UP = 1024
        /** 分片净载荷：给信封与 base64 膨胀留余量 */
        const val CHUNK_PAYLOAD = 2048

        fun parse(raw: String): WatchEnvelope {
            val json = JSONObject(raw)
            val version = json.optInt("protocolVersion", 0)
            require(version == PROTOCOL_VERSION) { "unsupported protocolVersion=$version" }
            val type = json.optString("type")
            require(type.isNotEmpty()) { "type is required" }
            val messageId = json.optString("messageId")
            require(messageId.isNotEmpty()) { "messageId is required" }
            return WatchEnvelope(
                protocolVersion = version,
                messageId = messageId,
                requestId = json.optString("requestId").takeIf { it.isNotEmpty() && it != "null" },
                deviceId = json.optString("deviceId", "watch"),
                type = type,
                timestamp = json.optLong("timestamp", System.currentTimeMillis()),
                sequence = json.optInt("sequence", 0),
                payload = json.optJSONObject("payload") ?: JSONObject(),
            )
        }
    }
}

/** 单片帧：{protocolVersion, messageId, chunk:{index,total,crc32,data}} */
data class WatchChunkFrame(
    val messageId: String,
    val index: Int,
    val total: Int,
    val crc32: String,
    val data: String,
)
