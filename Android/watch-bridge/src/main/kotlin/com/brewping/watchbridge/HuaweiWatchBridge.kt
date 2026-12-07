package com.brewping.watchbridge

import org.json.JSONObject

/**
 * 手机桥对现有 BrewPing 通信体系的唯一依赖面。
 *
 * 实现方**必须**复用既有能力，禁止另建一套连接：
 *  - 设备选择、配对令牌、鉴权头（Bearer + Timestamp + Nonce）来自现有 DeviceStore / DesktopApiClient；
 *  - 本接口只暴露 P1 需要的三个只读端点；
 *  - 写端点（POST /api/message、/api/approvals/*）在 P1 不开放，故不在此声明。
 */
interface DesktopGateway {
    /** GET /api/status */
    suspend fun status(): JSONObject
    /** GET /api/conversations */
    suspend fun conversations(): JSONObject
    /** GET /api/conversations/{id} */
    suspend fun conversation(id: String): JSONObject
}

/**
 * 手机侧桥：手表信封 ↔ 现有 Desktop HTTP。
 *
 * 职责：
 *  1. 分片重组（含 CRC 校验、缺片超时）
 *  2. 按 messageId 去重（Wear Engine 无"恰好一次"语义）
 *  3. 按类型分派到 [DesktopGateway]，把结果包回信封
 *  4. 写接口在 P1 一律拒绝（[ALLOW_MUTATING] = false）
 *
 * 不做的事：不做 Agent 会话管理、不做设备配对、不缓存业务数据。
 */
class HuaweiWatchBridge(
    private val transport: WatchTransport,
    private val desktop: DesktopGateway,
    private val logger: (String) -> Unit = {},
) {
    companion object {
        /** P1 只读；P3 开放写接口前必须完成认证与可靠性评审 */
        const val ALLOW_MUTATING = false
        private const val CHUNK_TIMEOUT_MS = 3_000L
        private const val DEDUPE_CAPACITY = 512
        private const val MAX_PENDING_MESSAGES = 32
    }

    private data class Pending(val total: Int, val parts: MutableMap<Int, ByteArray>, var at: Long)

    private val pending = LinkedHashMap<String, Pending>()
    private val seen = LinkedHashMap<String, Long>()
    private var outSequence = 0

    fun start() = transport.start()
    fun stop() = transport.stop()

    /** 入口：一帧原始字节（可能是单片信封，也可能是分片） */
    fun onFrame(bytes: ByteArray) {
        val raw = String(bytes, Charsets.UTF_8)
        val json = runCatching { JSONObject(raw) }.getOrElse {
            replyError(null, "BAD_JSON", "frame is not valid JSON")
            return
        }
        val messageId = json.optString("messageId")
        if (messageId.isEmpty()) {
            replyError(null, "BAD_FRAME", "messageId is required")
            return
        }

        val chunk = json.optJSONObject("chunk")
        val assembled: String? = if (chunk == null) raw else acceptChunk(messageId, chunk, json)
        if (assembled == null) return // 仍在等其它分片

        val envelope = runCatching { WatchEnvelope.parse(assembled) }.getOrElse {
            replyError(null, "BAD_ENVELOPE", it.message ?: "invalid envelope")
            return
        }
        if (!firstTime(envelope.messageId)) {
            logger("dedupe ${envelope.messageId}")
            return
        }
        dispatch(envelope)
    }

    /** 收到缺片超时后应主动要求的重传下标；由上层定时调用 */
    fun collectMissing(now: Long = System.currentTimeMillis()): List<Triple<String, Int, List<Int>>> {
        val out = mutableListOf<Triple<String, Int, List<Int>>>()
        for ((id, entry) in pending) {
            if (now - entry.at < CHUNK_TIMEOUT_MS) continue
            val gaps = (0 until entry.total).filter { !entry.parts.containsKey(it) }
            if (gaps.isNotEmpty()) out += Triple(id, entry.total, gaps)
            entry.at = now
        }
        return out
    }

    private fun acceptChunk(messageId: String, chunk: JSONObject, frame: JSONObject): String? {
        val index = chunk.optInt("index", -1)
        val total = chunk.optInt("total", 0)
        if (total <= 0 || index !in 0 until total) {
            replyError(null, "BAD_CHUNK", "invalid chunk index/total")
            return null
        }
        val entry = pending.getOrPut(messageId) {
            if (pending.size >= MAX_PENDING_MESSAGES) {
                pending.entries.minByOrNull { it.value.at }?.let { pending.remove(it.key) }
            }
            Pending(total, mutableMapOf(), System.currentTimeMillis())
        }
        if (entry.total != total) {
            replyError(null, "TOTAL_MISMATCH", "chunk total changed")
            return null
        }
        val data = android.util.Base64.decode(chunk.optString("data"), android.util.Base64.NO_WRAP)
        val crc = Crc32.of(data)
        if (crc != chunk.optString("crc32")) {
            replyError(null, "CRC_MISMATCH", "chunk crc mismatch")
            return null
        }
        entry.parts.putIfAbsent(index, data)
        if (entry.parts.size < entry.total) return null

        val out = java.io.ByteArrayOutputStream()
        for (i in 0 until entry.total) out.write(entry.parts[i] ?: return null)
        pending.remove(messageId)
        return String(out.toByteArray(), Charsets.UTF_8)
    }

    private fun firstTime(messageId: String, now: Long = System.currentTimeMillis()): Boolean {
        val cutoff = now - 5 * 60 * 1000
        seen.entries.removeAll { it.value < cutoff }
        if (seen.containsKey(messageId)) return false
        seen[messageId] = now
        while (seen.size > DEDUPE_CAPACITY) {
            val oldest = seen.entries.minByOrNull { it.value } ?: break
            seen.remove(oldest.key)
        }
        return true
    }

    private fun dispatch(env: WatchEnvelope) {
        when (env.type) {
            "device.ping" -> reply(env, "device.pong", JSONObject().put("echo", env.payload.opt("echo")))
            "sync.resync" -> {
                // 与 bridge-sim.js 一致：一次 resync 下发两条（设备状态 + 连接状态）
                val status = desktopStatusPayload()
                reply(env, "device.status", status)
                reply(
                    env,
                    "connection.status",
                    JSONObject()
                        .put("desktopOnline", status.optBoolean("desktopOnline", false))
                        .put("sessionState", status.optString("sessionState"))
                        .put("agentName", status.optString("defaultAgent")),
                )
            }
            "session.list.request" -> reply(env, "session.list.response", sessionListPayload(env))
            "session.detail.request" -> reply(env, "session.detail.response", sessionDetailPayload(env))
            "message.send", "task.cancel", "task.approval.result" ->
                if (ALLOW_MUTATING) replyError(env, "NOT_IMPLEMENTED", "P1 未实现")
                else replyError(env, "NOT_ALLOWED_IN_P1", "写入型接口在 P1 关闭")
            else -> replyError(env, "UNSUPPORTED_TYPE", "unknown type: ${env.type}")
        }
    }

    // 下面三个方法在真实实现里必须是 suspend 调用；此处用 runBlocking 仅为骨架可读，
    // P2 接入时改为协程作用域（禁止在主线程 runBlocking）。
    private fun desktopStatusPayload(): JSONObject = runCatching {
        val status = kotlinx.coroutines.runBlocking { desktop.status() }
        JSONObject()
            .put("host", status.optString("host"))
            .put("defaultAgent", status.optString("defaultAgent"))
            .put("desktopOnline", status.optString("status") == "online")
            .put("sessionState", status.optJSONObject("session")?.optString("status") ?: "")
    }.getOrElse { JSONObject().put("desktopOnline", false) }

    private fun sessionListPayload(env: WatchEnvelope): JSONObject = runCatching {
        val body = kotlinx.coroutines.runBlocking { desktop.conversations() }
        val list = body.optJSONArray("conversations") ?: org.json.JSONArray()
        val limit = env.payload.optInt("limit", 10)
        val out = org.json.JSONArray()
        for (i in 0 until list.length()) {
            val item = list.optJSONObject(i) ?: continue
            if (item.optBoolean("archived", false)) continue
            out.put(
                JSONObject()
                    .put("id", item.optString("id"))
                    .put("title", item.optString("title"))
                    .put("agentId", item.optString("agentId"))
                    .put("messageCount", item.optInt("messageCount"))
                    .put("updatedAtMs", item.optDouble("updatedAtMs", 0.0))
                    .put("isPinned", item.optBoolean("isPinned", false)),
            )
            if (out.length() >= limit) break
        }
        JSONObject().put("conversations", out)
    }.getOrElse { JSONObject().put("conversations", org.json.JSONArray()) }

    private fun sessionDetailPayload(env: WatchEnvelope): JSONObject = runCatching {
        val id = env.payload.optString("conversationId")
        if (id.isEmpty()) return@runCatching JSONObject().put("error", "conversationId is required")
        val body = kotlinx.coroutines.runBlocking { desktop.conversation(id) }
        val conv = body.optJSONObject("conversation") ?: JSONObject()
        val messages = conv.optJSONArray("messages") ?: org.json.JSONArray()
        val limit = env.payload.optInt("limit", 20)
        val from = maxOf(0, messages.length() - limit)
        val tail = org.json.JSONArray()
        for (i in from until messages.length()) tail.put(messages.optJSONObject(i))
        JSONObject()
            .put("conversationId", id)
            .put("title", conv.optString("title"))
            .put("truncated", messages.length() > tail.length())
            .put("messages", tail)
    }.getOrElse { JSONObject().put("error", "unavailable") }

    private fun reply(env: WatchEnvelope, type: String, payload: JSONObject) {
        emit(
            WatchEnvelope(
                messageId = java.util.UUID.randomUUID().toString(),
                requestId = env.messageId,
                deviceId = "bridge",
                type = type,
                sequence = ++outSequence,
                payload = payload,
            ),
        )
    }

    private fun replyError(env: WatchEnvelope?, code: String, message: String) {
        emit(
            WatchEnvelope(
                messageId = java.util.UUID.randomUUID().toString(),
                requestId = env?.messageId,
                deviceId = "bridge",
                type = "error",
                sequence = ++outSequence,
                payload = JSONObject().put("code", code).put("message", message),
            ),
        )
    }

    private fun emit(envelope: WatchEnvelope) {
        Chunking.split(envelope.toJson().toString(), WatchEnvelope.LIMIT_DOWN).forEach(transport::send)
    }
}

/** 与 HarmonyOS/shared/protocol/protocol.js 的 crc32 必须逐位一致 */
object Crc32 {
    private val table = IntArray(256) { i ->
        var c = i
        repeat(8) { c = if (c and 1 != 0) 0xEDB88320.toInt() xor (c ushr 1) else c ushr 1 }
        c
    }

    fun of(bytes: ByteArray): String {
        var crc = -1
        for (b in bytes) crc = (crc ushr 8) xor table[(crc xor b.toInt()) and 0xFF]
        return java.lang.String.format("%08x", crc.inv())
    }
}

/** 分片：与 JS 版 splitEnvelope 等价 */
object Chunking {
    fun split(rawJson: String, limit: Int): List<ByteArray> {
        val bytes = rawJson.toByteArray(Charsets.UTF_8)
        if (bytes.size <= limit) return listOf(bytes)
        val payload = minOf(WatchEnvelope.CHUNK_PAYLOAD, maxOf(256, limit - 512))
        val total = (bytes.size + payload - 1) / payload
        val messageId = JSONObject(rawJson).optString("messageId")
        return (0 until total).map { i ->
            val end = minOf(bytes.size, (i + 1) * payload)
            val slice = bytes.copyOfRange(i * payload, end)
            JSONObject()
                .put("protocolVersion", WatchEnvelope.PROTOCOL_VERSION)
                .put("messageId", messageId)
                .put(
                    "chunk",
                    JSONObject()
                        .put("index", i)
                        .put("total", total)
                        .put("crc32", Crc32.of(slice))
                        .put("data", android.util.Base64.encodeToString(slice, android.util.Base64.NO_WRAP)),
                )
                .toString().toByteArray(Charsets.UTF_8)
        }
    }
}
