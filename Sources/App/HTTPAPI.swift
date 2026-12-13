import Foundation

enum HTTPAPI {
    static func handle(_ request: HTTPRequest, router: CommandRouter, store: PairingStore = .shared) -> HTTPResponse {
        if request.path == "/api/devices" || request.path.hasPrefix("/api/devices/") {
            return devicesResponse(request, store: store)
        }
        // ---- 公开端点（不需要 token）----
        // 1) 配对入口：本身就是为了换取 token，不能要求 token；
        // 2) /api/status 只读健康检查，Mac 端自己的 DesktopCore 也要用它判活，
        //    不泄露命令内容，因此保持公开。
        if request.method == "POST", request.path == "/api/pair" {
            return pairResponse(request, store: store)
        }
        if request.method == "GET", request.path == "/api/status" {
            return statusResponse(router.route(.status))
        }

        // ---- 其余全部要求 Bearer token（写操作还要 timestamp + nonce）----
        if case .denied(let status, let error) = store.authorize(request) {
            var body: [String: Any] = ["success": false, "error": error]
            if let failure = DeviceCredentialStore.Failure(rawValue: error.replacingOccurrences(of: " ", with: "_")) {
                body["reason"] = failure.rawValue
            }
            return .json(status, status == 503 ? "Service Unavailable" : "Unauthorized", body)
        }

        switch (request.method, request.path) {
        case ("GET", "/api/protocol/state"):
            return protocolStateResponse()
        case ("GET", "/api/agents"):
            return agentsResponse()
        case ("POST", "/api/agents/default"):
            return setDefaultAgentResponse(request)
        case ("POST", "/api/message"):
            return messageResponse(request, router: router)
        case ("GET", "/api/approvals/mode"):
            return approvalModeResponse()
        case ("POST", "/api/approvals/mode"):
            return setApprovalModeResponse(request)
        case ("GET", "/api/approvals"):
            return approvalsListResponse()
        case let ("GET", path) where path.hasPrefix("/api/approvals/"):
            let id = String(path.dropFirst("/api/approvals/".count))
            return approvalStatusResponse(id)
        case let ("POST", path) where path.hasPrefix("/api/approvals/"):
            let id = String(path.dropFirst("/api/approvals/".count))
            return approvalDecideResponse(id, request: request, router: router)
        case ("GET", "/api/conversations"):
            return conversationsListResponse()
        case ("POST", "/api/conversations"):
            return conversationCreateResponse(request, router: router)
        case let ("POST", path) where path.hasPrefix("/api/conversations/") && path.hasSuffix("/activate"):
            let id = String(path.dropFirst("/api/conversations/".count).dropLast("/activate".count))
            return conversationActivateResponse(id)
        case let ("GET", path) where path.hasPrefix("/api/conversations/"):
            return conversationDetailResponse(String(path.dropFirst("/api/conversations/".count)))
        case let ("PATCH", path) where path.hasPrefix("/api/conversations/"):
            return conversationPatchResponse(String(path.dropFirst("/api/conversations/".count)), request: request)
        case let ("DELETE", path) where path.hasPrefix("/api/conversations/"):
            return conversationDeleteResponse(String(path.dropFirst("/api/conversations/".count)))
        case ("POST", "/api/session/stop"):
            return lifecycleResponse(router.route(.stopSession))
        case ("POST", "/api/session/start"):
            return lifecycleResponse(router.route(.startSession))
        case ("POST", "/api/discovery/refresh"):
            return discoveryRefreshResponse()
        case ("GET", "/api/message"):
            return .json(405, "Method Not Allowed", ["success": false, "error": "use POST /api/message or GET /api/message/:id"])
        case let ("GET", path) where path.hasPrefix("/api/agents/") && path.hasSuffix("/models"):
            let agentID = String(path.dropFirst("/api/agents/".count).dropLast("/models".count))
            return agentModelsResponse(agentID)
        case let ("POST", path) where path.hasPrefix("/api/agents/") && path.hasSuffix("/switch"):
            let agentID = String(path.dropFirst("/api/agents/".count).dropLast("/switch".count))
            return agentSwitchResponse(agentID)
        case ("POST", "/api/agents/models/default"):
            return setDefaultModelResponse(request)
        case ("GET", "/api/folders/roots"):
            return folderRootsResponse()
        case ("GET", "/api/folders"):
            return folderBrowseResponse(request)
        case ("POST", "/api/agents/workdir"):
            return setAgentWorkdirResponse(request)
        case let ("GET", path) where path.hasPrefix("/api/message/"):
            let id = String(path.dropFirst("/api/message/".count))
            return commandResponse(id)
        case ("POST", "/api/status"):
            return .json(405, "Method Not Allowed", ["success": false, "error": "use GET /api/status"])
        default:
            return .json(404, "Not Found", ["success": false, "error": "not found"])
        }
    }

    /// The same metadata/mutations used by the local desktop. A missing peer address
    /// (including relay requests) is never evidence of a trusted caller.
    static func devicesResponse(_ request: HTTPRequest, store: PairingStore) -> HTTPResponse {
        guard request.isLocalProcess else {
            return .json(403, "Forbidden", ["success": false, "error": "device management is local-process only"])
        }
        do {
            if request.method == "GET", request.path == "/api/devices" {
                let encoder = JSONEncoder()
                encoder.dateEncodingStrategy = .iso8601
                guard let object = try JSONSerialization.jsonObject(with: encoder.encode(store.pairedDevices())) as? [String: Any] else {
                    throw DeviceCredentialStore.Failure.storageUnavailable
                }
                return .json(200, "OK", object)
            }
            if request.method == "POST", request.path == "/api/devices/revoke-all" {
                try store.revokeAllDevices()
                return .json(200, "OK", ["success": true])
            }
            let prefix = "/api/devices/"
            if request.path.hasPrefix(prefix) {
                let id = String(request.path.dropFirst(prefix.count))
                let found: Bool
                if request.method == "DELETE" { found = try store.revokeDevice(id) }
                else if request.method == "PATCH" {
                    guard let body = try? JSONSerialization.jsonObject(with: request.body) as? [String: Any],
                          let name = body["name"] as? String else {
                        return .json(400, "Bad Request", ["success": false, "error": "expected device name"])
                    }
                    found = try store.renameDevice(id, name: name)
                } else { return .json(405, "Method Not Allowed", ["success": false]) }
                return .json(found ? 200 : 404, found ? "OK" : "Not Found", ["success": found])
            }
            return .json(405, "Method Not Allowed", ["success": false])
        } catch DeviceCredentialStore.Failure.invalidMetadata {
            return .json(400, "Bad Request", ["success": false, "error": "invalid device metadata"])
        } catch {
            return .json(503, "Service Unavailable", ["success": false, "error": "credential storage unavailable"])
        }
    }

    /// `POST /api/pair` —— 用 6 位配对码换取长期 token。
    ///
    /// 请求：`{"code": "123456", "deviceName": "iPhone"}`
    /// 响应：`{"success": true, "token": "<bp1.credentialId.secret>", "deviceId": "...", "deviceName": "..."}`
    ///
    /// `store` / `deviceInfo` 有默认值，生产路径不变；测试注入独立实例，
    /// 避免读写开发机上真实的 `~/.brewping/pairing.json`。
    static func pairResponse(
        _ request: HTTPRequest,
        store: PairingStore = .shared,
        deviceInfo: () -> (id: String, name: String) = {
            (
                DeviceIdentity.loadOrCreate().deviceId,
                Host.current().localizedName ?? ProcessInfo.processInfo.hostName
            )
        }
    ) -> HTTPResponse {
        guard let object = try? JSONSerialization.jsonObject(with: request.body, options: []),
              let body = object as? [String: Any],
              let code = body["code"] as? String, !code.isEmpty else {
            return .json(400, "Bad Request", [
                "success": false,
                "error": "expected JSON body {\"code\": \"123456\"}"
            ])
        }

        // 配对码一次性且 10 分钟过期：换不到就说明码错了或已失效，
        // 不区分这两种情况，避免给暴力枚举提供反馈。
        // 失败到阈值后按来源冷却，并有一层全局冷却兜底（防换源绕过）。
        switch store.exchange(code: code, source: request.remoteAddress,
                              deviceName: body["deviceName"] as? String ?? "Unknown device",
                              platform: body["platform"] as? String ?? "unknown") {
        case .token(let token):
            // 配对码此刻已被消费（一次性）。UI 层靠这条通知得知「有设备配对成功」，
            // 否则向导终步只会看到 QR 消失（url=nil）而没有任何成功反馈。
            NotificationCenter.default.post(name: PairingStore.devicePairedNotification, object: nil)
            let identity = deviceInfo()
            return .json(200, "OK", [
                "success": true,
                "token": token,
                "credentialId": String(token.split(separator: ".")[1]),
                "deviceId": identity.id,
                "deviceName": identity.name
            ] as [String: Any])

        case .deviceLimit:
            return .json(409, "Conflict", ["success": false, "error": "paired device limit reached"])
        case .invalidMetadata:
            return .json(400, "Bad Request", ["success": false, "error": "invalid device metadata"])
        case .storageUnavailable:
            return .json(503, "Service Unavailable", ["success": false, "error": "credential storage unavailable"])

        case .invalidCode:
            return .json(401, "Unauthorized", [
                "success": false,
                "error": "invalid or expired pairing code"
            ])

        case .rateLimited(let retryAfter):
            // 只回「稍后再试」，不透露码对不对、也不透露限速是按来源还是全局。
            let seconds = max(1, Int(retryAfter.rounded(.up)))
            return .json(429, "Too Many Requests", [
                "success": false,
                "error": "too many pairing attempts, retry later"
            ], headers: ["Retry-After": "\(seconds)"])
        }
    }

    private static func discoveryRefreshResponse() -> HTTPResponse {
        // 强制重新扫描：重新读取各 Agent 真实配置（PATH + 版本 + 本机 Provider/Model）。
        // AgentDiscovery 缓存 60s，force=true 绕过缓存。
        // AgentConfigDiscovery 每次直接读文件，无缓存。
        // 失败时保留上次已知配置（AgentDiscovery 内部 lastSuccessful 保护）。
        let discovered = AgentDiscovery.shared.discover(force: true)
        let defaultID = AgentManager.shared.defaultAgentID

        var agents: [[String: Any]] = []
        var errors: [String] = []

        for detected in discovered {
            var entry: [String: Any] = [
                "id": detected.id,
                "name": detected.name,
                "installed": detected.installed,
                "version": detected.version ?? ""
            ]
            if detected.installed {
                let config = AgentConfigDiscovery.discover(agentId: detected.id)
                entry["providers"] = config.providers.map { p -> [String: Any] in
                    ["id": p.id, "name": p.name, "modelCount": p.models.count]
                }
                entry["activeModelId"] = config.activeModelId ?? NSNull()
                if let err = config.error { errors.append("\(detected.name): \(err)") }
            }
            entry["active"] = detected.id == defaultID
            agents.append(entry)
        }

        var object: [String: Any] = [
            "success": true,
            "status": errors.isEmpty ? "updated" : "updated_with_warnings",
            "agents": agents
        ]
        if !errors.isEmpty { object["errors"] = errors }
        return .json(200, "OK", object)
    }

    private static func agentModelsResponse(_ agentID: String) -> HTTPResponse {
        guard !agentID.isEmpty,
              AgentDiscovery.catalog.contains(where: { $0.id == agentID }) else {
            return .json(404, "Not Found", ["success": false, "error": "unknown agent"])
        }
        let config = AgentConfigDiscovery.discover(agentId: agentID)
        let defaultModelId = AgentManager.shared.defaultModel(for: agentID)
        let providers = config.providers.map { provider -> [String: Any] in
            var p: [String: Any] = ["id": provider.id, "name": provider.name]
            if let base = provider.baseURL { p["baseURL"] = base }
            p["models"] = provider.models.map { model -> [String: Any] in
                [
                    "id": model.id,
                    "name": model.name,
                    "available": model.available,
                    "isActive": model.isActive,
                    "isDefault": model.id == defaultModelId
                ]
            }
            return p
        }
        return .json(200, "OK", [
            "agentId": agentID,
            "providers": providers,
            "activeModelId": config.activeModelId ?? NSNull(),
            "preferredModelId": defaultModelId ?? NSNull(),
            "preferredProviderId": AgentManager.shared.defaultModelProvider(for: agentID) ?? NSNull(),
            // 配置指纹：移动端把它并进缓存键，本机配置一变就自动重拉模型列表。
            "configVersion": AgentConfigDiscovery.configVersion(agentId: agentID)
        ] as [String: Any])
    }

    private static func setDefaultModelResponse(_ request: HTTPRequest) -> HTTPResponse {
        guard let object = try? JSONSerialization.jsonObject(with: request.body, options: []),
              let body = object as? [String: Any],
              let agentID = body["agentId"] as? String, !agentID.isEmpty else {
            return .json(400, "Bad Request", ["success": false, "error": "expected JSON body {\"agentId\": \"...\", \"modelId\": \"...\"}"])
        }
        let modelId = body["modelId"] as? String
        let providerId = body["providerId"] as? String
        AgentManager.shared.setDefaultModel(modelId, providerId: providerId, for: agentID)
        return .json(200, "OK", [
            "success": true,
            "agentId": agentID,
            "modelId": modelId ?? NSNull(),
            "providerId": providerId ?? NSNull()
        ] as [String: Any])
    }

    private static func protocolStateResponse() -> HTTPResponse {
        let snapshot = ProtocolStateService.snapshot(deviceOnline: true)
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = (try? encoder.encode(snapshot)) ?? Data("{}".utf8)
        return HTTPResponse(status: 200, reason: "OK", body: data)
    }

    // MARK: - 目录浏览 / Agent 工作目录（iOS 目录选择器；契约对齐 Windows folder_api.rs）

    /// `GET /api/folders/roots` → 根列表（home + `/` + `/Volumes` 卷）。
    /// 注意：响应是**裸对象**（不包 success 信封），iOS 直接按 RootsInfo 解码。
    private static func folderRootsResponse() -> HTTPResponse {
        let encoder = JSONEncoder()
        guard let data = try? encoder.encode(FolderBrowser.roots()) else {
            return .json(500, "Internal Server Error", ["success": false, "error": "encode roots failed"])
        }
        return HTTPResponse(status: 200, reason: "OK", body: data)
    }

    /// `GET /api/folders?path=&hidden=0|1&limit=&cursor=` —— 浏览子目录（只返回目录）。
    /// `cursor` = 上一页回传的 offset 字符串（iOS 原样回传，不解析）。
    /// `hidden=0` 时过滤点前缀目录；缺省/1 = 原样返回（条目自带 hidden 标记）。
    private static func folderBrowseResponse(_ request: HTTPRequest) -> HTTPResponse {
        let items = request.queryItems
        let offset = items["cursor"].flatMap(Int.init) ?? 0
        do {
            let result = try FolderBrowser.browse(
                path: items["path"],
                limit: items["limit"].flatMap(Int.init),
                offset: offset
            )
            // hidden 过滤在分页**之后**做：下一页 offset 必须基于未过滤的页宽，
            // 否则客户端翻页会跳条目。
            var entries = result.entries
            if items["hidden"] != "1" {
                entries = entries.filter { !$0.hidden }
            }
            let nextCursor: String? = result.truncated
                ? String(offset + result.entries.count)
                : nil
            let object: [String: Any] = [
                "path": result.path,
                "parentPath": result.parentPath ?? NSNull(),
                "entries": entries.map { entry in
                    [
                        "name": entry.name,
                        "absolutePath": entry.absolutePath,
                        "isSymlink": entry.isSymlink,
                        "hidden": entry.hidden
                    ]
                },
                "truncated": result.truncated,
                "nextCursor": nextCursor ?? NSNull()
            ]
            return .json(200, "OK", object)
        } catch let error as FolderBrowser.BrowseError {
            // 错误码与 iOS FolderBrowserStore 的映射对齐：
            // permission-denied → 「无权限」锁态；path-invalid → 「路径不存在」。
            switch error {
            case .permissionDenied:
                return .json(403, "Forbidden", ["success": false, "error": "permission-denied"])
            case .pathInvalid, .notADirectory:
                return .json(400, "Bad Request", ["success": false, "error": "path-invalid"])
            }
        } catch {
            return .json(400, "Bad Request", ["success": false, "error": "path-invalid"])
        }
    }

    /// `POST /api/agents/workdir` —— body `{"agentId": "...", "path": "..."}`。
    /// `path` 空串/null = 清除偏好。错误码与 iOS `workdirErrorMessage` 映射对齐。
    private static func setAgentWorkdirResponse(_ request: HTTPRequest) -> HTTPResponse {
        guard let object = try? JSONSerialization.jsonObject(with: request.body, options: []),
              let body = object as? [String: Any],
              let agentID = body["agentId"] as? String, !agentID.isEmpty else {
            return .json(400, "Bad Request", [
                "success": false,
                "error": "expected JSON body {\"agentId\": \"...\", \"path\": \"...\"}"
            ])
        }
        guard AgentDiscovery.catalog.contains(where: { $0.id == agentID }) else {
            return .json(404, "Not Found", ["success": false, "error": "unknown agent"])
        }
        // opencode 是 stub：执行链不支持 workdir，拒绝语义与 Windows 一致
        if agentID == "opencode" {
            return .json(400, "Bad Request",
                         ["success": false, "error": "opencode does not support workdir"])
        }
        let rawPath = (body["path"] as? String) ?? ""
        let trimmed = rawPath.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
            // 清除偏好
            _ = DesktopCommands.setAgentWorkdir(agentID, path: nil)
            return .json(200, "OK", ["success": true, "agentId": agentID, "workdir": NSNull()])
        }
        // 🚨 先校验再写入：非法路径不能把既有偏好顺手清掉（WorkdirPrefs.set 的
        // 语义是"normalize 失败 = 移除"，HTTP 层必须拦在前面回 400）。
        guard let normalized = try? FolderBrowser.validateWorkdir(trimmed) else {
            return .json(400, "Bad Request", ["success": false, "error": "path-invalid"])
        }
        _ = DesktopCommands.setAgentWorkdir(agentID, path: normalized)
        return .json(200, "OK", ["success": true, "agentId": agentID, "workdir": normalized])
    }

    private static func agentsResponse() -> HTTPResponse {
        let defaultID = AgentManager.shared.defaultAgentID
        let agents = AgentDiscovery.shared.discover().map { agent -> [String: Any] in
            var object: [String: Any] = [
                "id": agent.id,
                "name": agent.name,
                "command": agent.command,
                "installed": agent.installed,
                "active": agent.id == defaultID,
                "executable": agent.id == AgentManager.sessionAgentID
                    || AgentManager.shared.provider(for: agent.id) != nil
            ]
            if let version = agent.version { object["version"] = version }
            // 当前生效目录的 agent 级偏好（对话级覆盖在 conversation detail 里）。
            // iOS 的目录条用它做回落显示；未设置为 null。
            object["workdir"] = WorkdirPrefs.shared.get(agentID: agent.id) ?? NSNull()
            return object
        }
        return .json(200, "OK", ["agents": agents, "defaultAgent": defaultID])
    }

    private static func setDefaultAgentResponse(_ request: HTTPRequest) -> HTTPResponse {
        guard let object = try? JSONSerialization.jsonObject(with: request.body, options: []),
              let body = object as? [String: Any],
              let agentID = body["agent"] as? String, !agentID.isEmpty else {
            return .json(400, "Bad Request", ["success": false, "error": "expected JSON body {\"agent\": \"<id>\"}"])
        }
        switch AgentManager.shared.setDefaultAgent(agentID) {
        case .success:
            return .json(200, "OK", ["success": true, "defaultAgent": agentID])
        case .failure(let error):
            return .json(409, "Conflict", ["success": false, "error": error.description])
        }
    }

    private static func statusResponse(_ resp: AgentResponse) -> HTTPResponse {
        let defaultID = AgentManager.shared.defaultAgentID
        let session: Any = resp.ok
            ? [
                "id": resp.sessionID ?? "",
                "agent": defaultID,
                "agentName": AgentManager.shared.agentName(for: defaultID),
                "status": resp.status ?? "unknown"
            ]
            : NSNull()

        // 多 Agent 状态列表
        let agents: [[String: Any]] = AgentManager.shared.registeredAgents.map { agent in
            [
                "id": agent.id,
                "name": agent.name,
                "status": agent.status.rawValue
            ]
        }

        return .json(200, "OK", [
            "status": "online",
            "host": Host.current().localizedName ?? ProcessInfo.processInfo.hostName,
            "defaultAgent": defaultID,
            "activeAgent": defaultID,
            "session": session,
            "agents": agents
        ] as [String: Any])
    }

    private static func agentSwitchResponse(_ agentId: String) -> HTTPResponse {
        guard !agentId.isEmpty else {
            return .json(400, "Bad Request", ["success": false, "error": "agentId is required"])
        }
        guard AgentDiscovery.catalog.contains(where: { $0.id == agentId }) else {
            return .json(404, "Not Found", ["success": false, "error": "unknown agent: \(agentId)"])
        }

        AgentManager.shared.switchActiveAgent(agentId)
        return .json(200, "OK", [
            "success": true,
            "activeAgent": agentId
        ] as [String: Any])
    }

    private static func lifecycleResponse(_ resp: AgentResponse) -> HTTPResponse {
        if resp.ok {
            var object: [String: Any] = ["success": true]
            if let sessionID = resp.sessionID { object["sessionId"] = sessionID }
            if let status = resp.status { object["status"] = status }
            return .json(200, "OK", object)
        }
        return .json(409, "Conflict", ["success": false, "error": resp.error ?? "request failed"])
    }

    private static var appendedCommandIDs = Set<String>()
    private static let appendLock = NSLock()
    private static let maxAppendedIDs = 500

    private static func messageResponse(_ request: HTTPRequest, router: CommandRouter) -> HTTPResponse {
        guard let object = try? JSONSerialization.jsonObject(with: request.body, options: []),
              let body = object as? [String: Any],
              let text = body["text"] as? String else {
            return .json(400, "Bad Request", ["success": false, "error": "expected JSON body {\"text\": \"...\"}"])
        }

        // ── 幂等（任务 §14）──────────────────────────────────────────────────
        // Wear / 手机网络超时后重试时带同一个客户端 commandId：若桌面端已注册过
        // 该命令（含执行中 / 已完成），直接返回其当前状态，**绝不重复执行**。
        // 挂在授权门卫上的命令（pending_approval）不在 CommandStore 里，重试会
        // 重新走授权判定 —— 与首次行为一致。老客户端不传该字段，行为不变。
        if let clientID = body["commandId"] as? String, !clientID.isEmpty,
           let existing = CommandStore.shared.get(clientID) {
            return .json(200, "OK", [
                "success": true,
                "commandId": existing.commandId,
                "sessionId": existing.sessionId,
                "status": existing.status.rawValue
            ])
        }

        // 对话路由（三层回落：显式 ID → 当前激活对话 → 以当前默认 Agent 新建）
        // 与授权判定、执行都走 `ConversationCommandService` —— 桌面端 UI 走同一条路径，
        // 不存在"手机端生效、桌面端不生效"的分叉。
        do {
            let outcome = try ConversationCommandService.submit(
                text: text,
                conversationID: body["conversationId"] as? String,
                router: router,
                policy: .reuseActive,
                source: .http
            )
            switch outcome {
            case .pending(let approval):
                return pendingApprovalResponse(approval)
            case .ok(let success):
                return .json(200, "OK", [
                    "success": true,
                    "commandId": success.commandID,
                    "sessionId": success.sessionID ?? "",
                    "status": success.status ?? CommandStatus.queued.rawValue
                ])
            }
        } catch let error as ConversationCommandService.SubmitError {
            return .json(submitErrorStatus(error), "Error", [
                "success": false,
                "error": error.errorDescription ?? "send failed"
            ])
        } catch {
            return .json(500, "Internal Server Error", ["success": false, "error": "\(error)"])
        }
    }

    /// 提交失败 → HTTP 状态码。与改造前的分段返回一一对应。
    private static func submitErrorStatus(_ error: ConversationCommandService.SubmitError) -> Int {
        switch error {
        case .emptyText: return 400
        case .conversationNotFound: return 404
        case .conversationArchived, .conversationHasNoText: return 409
        case .sendFailed: return 409
        }
    }

    // MARK: - Approval (授权确认) endpoints

    private static func approvalDict(_ approval: PendingApproval) -> [String: Any] {
        [
            "id": approval.id,
            "text": approval.text,
            "reasons": approval.reasons.map { ["code": $0.code, "detail": $0.detail] },
            "createdAt": ISO8601DateFormatter().string(from: approval.createdAt)
        ]
    }

    private static func pendingApprovalResponse(_ approval: PendingApproval) -> HTTPResponse {
        .json(200, "OK", [
            "success": true,
            "status": "pending_approval",
            "approval": approvalDict(approval)
        ])
    }

    private static func approvalsListResponse() -> HTTPResponse {
        let approvals = ApprovalGate.shared.pendingApprovals().map { approvalDict($0) }
        return .json(200, "OK", ["success": true, "approvals": approvals])
    }

    /// `GET /api/approvals/{id}` —— 一条审批现在的处境。
    ///
    /// 为什么必须有它：挂起的命令**在批准之前没有 commandId**（commandId 是真正执行时
    /// 才生成的）。客户端关掉确认弹窗后，旧版只能轮询 `GET /api/approvals` 看「它还在不在」，
    /// 一旦消失就靠「对话转录里最新出现的 commandId」猜是不是自己那条 —— 同一对话里
    /// 别的设备发一条命令就会认错。这里由桌面端**自己**记住 `approvalID → 终态 + commandId`，
    /// 关联因此是确定的。
    ///
    /// 响应（全部 200，除未知 id）：
    /// - `{"status": "pending", "approval": {...}}` —— 还挂着，没结论
    /// - `{"status": "approved", "commandId": "cmd_…"}` —— 已批准且已派发
    /// - `{"status": "approved"}` —— 已批准、commandId 还没挂上（毫秒级窗口，继续等）
    /// - `{"status": "denied"}` / `{"status": "expired"}` / `{"status": "failed", "error": "…"}`
    /// - 404 `unknown or expired approval` —— 服务端不认识（重启过 / 记录已淘汰）
    ///
    /// 纯增量端点：老客户端不会调它；老桌面端没有它（新客户端有回落路径）。
    ///
    /// 🚨 状态只能来自**一次** `gate.snapshot(id:)`：早期实现先查终态、再查 pending，
    /// 两次独立加锁之间存在「已从 pending 移出、终态也已写入」的切换点，若另一台设备
    /// 正好在此刻批准/拒绝，两次查询会分别落到写入前后而都得不到结果 → 错误 404。
    static func approvalStatusResponse(_ id: String, gate: ApprovalGate = .shared) -> HTTPResponse {
        guard !id.isEmpty, !id.hasPrefix("mode") else {
            return .json(404, "Not Found", ["success": false, "error": "unknown approval"])
        }
        switch gate.snapshot(id: id) {
        case .resolved(let outcome):
            var object: [String: Any] = [
                "success": true,
                "status": outcome.status.rawValue
            ]
            if let commandID = outcome.commandID, !commandID.isEmpty {
                object["commandId"] = commandID
            }
            if let conversationID = outcome.conversationID, !conversationID.isEmpty {
                object["conversationId"] = conversationID
            }
            if let error = outcome.error, !error.isEmpty {
                object["error"] = error
            }
            return .json(200, "OK", object)
        case .pending(let approval):
            return .json(200, "OK", [
                "success": true,
                "status": "pending",
                "approval": approvalDict(approval)
            ])
        case .unknown:
            return .json(404, "Not Found", ["success": false, "error": "unknown or expired approval"])
        }
    }

    private static func approvalDecideResponse(_ id: String, request: HTTPRequest, router: CommandRouter) -> HTTPResponse {
        guard !id.isEmpty, !id.hasPrefix("mode") else {
            return .json(404, "Not Found", ["success": false, "error": "unknown approval"])
        }
        guard let object = try? JSONSerialization.jsonObject(with: request.body, options: []),
              let body = object as? [String: Any],
              let action = body["action"] as? String else {
            return .json(400, "Bad Request", ["success": false, "error": "expected JSON body {\"action\": \"approve\"|\"deny\"|\"always_approve\"}"])
        }
        do {
            guard let outcome = try ConversationCommandService.decide(
                id: id, action: action, router: router, source: .http
            ) else {
                return .json(404, "Not Found", ["success": false, "error": "unknown or expired approval"])
            }
            if outcome.status == "denied" {
                var object: [String: Any] = ["success": true, "status": "denied"]
                // 拒绝也回传归属：手机端（尤其 Watch 来源）用它把回执对到正确的对话页。
                if let conversationID = outcome.conversationID, !conversationID.isEmpty {
                    object["conversationId"] = conversationID
                }
                return .json(200, "OK", object)
            }
            var object: [String: Any] = [
                "success": true,
                "status": "executed",
                "commandId": outcome.commandID ?? ""
            ]
            // 🚨 手机端可能没传 conversationId（Watch 语音路径），批准成功后由桌面端
            // 告诉它真实归属；缺了它，Watch 的完成回执会对不上对话页。
            if let conversationID = outcome.conversationID, !conversationID.isEmpty {
                object["conversationId"] = conversationID
            }
            return .json(200, "OK", object)
        } catch let error as ConversationCommandService.SubmitError {
            let status = submitErrorStatus(error)
            return .json(status, "Error", [
                "success": false,
                "error": error.errorDescription ?? "decision failed"
            ])
        } catch {
            return .json(500, "Internal Server Error", ["success": false, "error": "\(error)"])
        }
    }

    private static func approvalModeResponse() -> HTTPResponse {
        .json(200, "OK", ["success": true, "mode": ApprovalGate.shared.currentMode.rawValue])
    }

    private static func setApprovalModeResponse(_ request: HTTPRequest) -> HTTPResponse {
        guard let object = try? JSONSerialization.jsonObject(with: request.body, options: []),
              let body = object as? [String: Any],
              let raw = body["mode"] as? String,
              let mode = ApprovalMode(rawValue: raw) else {
            return .json(400, "Bad Request", ["success": false, "error": "expected JSON body {\"mode\": \"safe\"|\"askAll\"|\"auto\"}"])
        }
        ApprovalGate.shared.setMode(mode)
        return .json(200, "OK", ["success": true, "mode": mode.rawValue])
    }

    private static func commandResponse(_ id: String) -> HTTPResponse {
        guard !id.isEmpty, let info = CommandStore.shared.get(id) else {
            return .json(404, "Not Found", ["success": false, "error": "unknown commandId"])
        }

        // 当命令完成时，将输出写入对应 Agent 的 TerminalState（仅一次）
        if (info.status == .completed || info.status == .completedWithRaw || info.status == .failed) {
            appendLock.lock()
            let alreadyAppended = appendedCommandIDs.contains(id)
            if !alreadyAppended {
                appendedCommandIDs.insert(id)
                if appendedCommandIDs.count > maxAppendedIDs {
                    appendedCommandIDs.removeAll(keepingCapacity: false)
                    appendedCommandIDs.insert(id)
                }
            }
            appendLock.unlock()

            if !alreadyAppended {
                let agentId = AgentManager.shared.activeAgentID
                if let state = AgentManager.shared.terminalState(for: agentId) {
                    let outputText = info.response ?? info.rawOutput ?? info.error ?? "(no output)"
                    let outputType: OutputType = info.status == .failed ? .error : .normal
                    DispatchQueue.main.async {
                        for line in outputText.split(separator: "\n", omittingEmptySubsequences: false) {
                            state.appendLine(String(line), type: outputType)
                        }
                        state.setStatus(.idle)
                    }
                }
            }
        }

        var object: [String: Any] = [
            "commandId": info.commandId,
            "sessionId": info.sessionId,
            "status": info.status.rawValue,
            "createdAt": ISO8601DateFormatter().string(from: info.createdAt)
        ]
        // 服务端**权威**执行阶段快照（任务 §13）：由命令真实状态 + 输出活跃时刻
        // 推导，stalled 在这里判（客户端绝不自己按时间猜）。阶段词表与
        // `ConversationRun.RunPhase` 对齐；老客户端可忽略该字段。
        let lastOutputAt = RunStatusTracker.shared.lastOutputAt(commandId: id)
        object["run"] = [
            "commandId": id,
            "phase": RunPhaseDTO.derive(status: info.status.rawValue, lastOutputAt: lastOutputAt),
            "startedAtMs": Int(info.createdAt.timeIntervalSince1970 * 1000),
            "lastOutputAtMs": lastOutputAt.map { Int($0.timeIntervalSince1970 * 1000) } ?? NSNull(),
            "updatedAtMs": Int(Date().timeIntervalSince1970 * 1000)
        ]
        if let response = info.response { object["response"] = response }
        if let rawOutput = info.rawOutput { object["rawOutput"] = rawOutput }
        if let error = info.error { object["error"] = error }
        if let failureReason = info.failureReason { object["failureReason"] = failureReason }
        if let modelId = info.modelId { object["modelId"] = modelId }
        if let duration = info.duration { object["duration"] = (duration * 10).rounded() / 10 }
        if let completedAt = info.completedAt {
            object["completedAt"] = ISO8601DateFormatter().string(from: completedAt)
        }
        return .json(200, "OK", object)
    }

    // MARK: - Conversations (多对话管理；契约与 Windows 端 /api/conversations 逐字对齐)

    private static func conversationsListResponse() -> HTTPResponse {
        let conversations = ConversationStore.shared.list(includeArchived: true).map { $0.apiObject }
        return .json(200, "OK", ["success": true, "conversations": conversations])
    }

    private static func conversationDetailResponse(_ id: String) -> HTTPResponse {
        guard !id.isEmpty, let conv = ConversationStore.shared.get(id) else {
            return .json(404, "Not Found", ["success": false, "error": "conversation not found"])
        }
        return .json(200, "OK", ["success": true, "conversation": conv.apiObject])
    }

    private static func conversationCreateResponse(_ request: HTTPRequest, router: CommandRouter) -> HTTPResponse {
        guard let object = try? JSONSerialization.jsonObject(with: request.body, options: []),
              let body = object as? [String: Any] else {
            return .json(400, "Bad Request", ["success": false, "error": "expected JSON body {\"agentId\": \"...\", \"firstMessage\"?: \"...\"}"])
        }
        let agentID = (body["agentId"] as? String) ?? AgentManager.shared.defaultAgentID
        guard !agentID.isEmpty else {
            return .json(400, "Bad Request", ["success": false, "error": "agentId is empty"])
        }
        guard AgentDiscovery.shared.discover().contains(where: { $0.id == agentID }) else {
            return .json(400, "Bad Request", ["success": false, "error": "unknown agent: \(agentID)"])
        }

        let store = ConversationStore.shared
        let conv = store.createWithOptions(
            agentID: agentID,
            workdir: body["workdir"] as? String,
            approvalMode: body["approvalMode"] as? String
        )
        // 无 active 对话时激活（有 active 不动 —— 切换必须显式）
        if store.activeConversation() == nil {
            store.setActiveConversation(conv.id)
        }

        var payload: [String: Any] = [
            "success": true,
            "conversation": store.get(conv.id)?.apiObject ?? conv.apiObject
        ]
        // 首条消息 → 立即提交执行（转录由执行链路唯一写入）。
        // 响应契约（与 Windows `handle_create_conversation` 对齐）：submitStatus
        // 必给；命令进入执行时补 commandId / status；命中授权门卫时补
        // status="pending_approval"（客户端据此弹确认，而不是把消息吞掉）。
        let firstMessage = (body["firstMessage"] as? String) ?? ""
        if !firstMessage.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            do {
                switch try ConversationCommandService.submit(
                    text: firstMessage,
                    conversationID: conv.id,
                    router: router,
                    policy: .reuseActive,
                    source: .http
                ) {
                case .pending(let approval):
                    payload["submitStatus"] = 200
                    payload["status"] = "pending_approval"
                    payload["approval"] = approvalDict(approval)
                case .ok(let success):
                    payload["submitStatus"] = 200
                    payload["commandId"] = success.commandID
                    payload["status"] = success.status ?? CommandStatus.queued.rawValue
                }
            } catch let error as ConversationCommandService.SubmitError {
                payload["submitStatus"] = submitErrorStatus(error)
            } catch {
                payload["submitStatus"] = 500
            }
        }
        return .json(200, "OK", payload)
    }

    private static func conversationPatchResponse(_ id: String, request: HTTPRequest) -> HTTPResponse {
        let store = ConversationStore.shared
        guard store.get(id) != nil else {
            return .json(404, "Not Found", ["success": false, "error": "conversation not found"])
        }
        guard let object = try? JSONSerialization.jsonObject(with: request.body, options: []),
              let body = object as? [String: Any] else {
            return .json(400, "Bad Request", ["success": false, "error": "expected JSON body"])
        }

        // 归档前置检查：存在在飞命令 → 409（等命令终态再归档）
        if (body["archived"] as? Bool) == true,
           let conv = store.get(id), let cmdID = conv.latestCommandId,
           let cmd = CommandStore.shared.get(cmdID),
           cmd.status == .queued || cmd.status == .sent || cmd.status == .working {
            return .json(409, "Conflict", [
                "success": false,
                "error": "conversation has a command in flight — wait for it to finish"
            ])
        }
        // 恢复前置检查：绑定目录必须仍存在
        if (body["archived"] as? Bool) == false,
           let conv = store.get(id),
           let dir = ConversationStore.workdirMissing(conv) {
            return .json(409, "Conflict", [
                "success": false,
                "error": "workdir no longer exists: \(dir) — change the working folder before restoring"
            ])
        }

        do {
            if let workdir = body["workdir"] as? String {
                _ = try store.setWorkdir(id: id, workdir: workdir)
            }
            // 切换对话绑定的 Agent（必须真实存在；服务端自动清除该对话的模型覆盖）
            if let agentID = body["agentId"] as? String, !agentID.isEmpty {
                guard AgentDiscovery.shared.discover().contains(where: { $0.id == agentID }) else {
                    return .json(400, "Bad Request", ["success": false, "error": "unknown agent: \(agentID)"])
                }
                _ = try store.setAgent(id: id, agentID: agentID)
            }
            if let mode = body["approvalMode"] as? String {
                _ = try store.setApprovalMode(id: id, mode: mode)
            }
            if let modelID = body["modelId"] as? String {
                _ = try store.setModel(id: id, modelID: modelID, providerID: body["modelProviderId"] as? String)
            }
            let summary = try store.patch(
                id: id,
                title: body["title"] as? String,
                archived: body["archived"] as? Bool,
                pinned: body["pinned"] as? Bool
            )
            // 归档 active 对话 → active 置空
            if (body["archived"] as? Bool) == true, store.activeConversation() == id {
                store.setActiveConversation(nil)
            }
            return .json(200, "OK", ["success": true, "conversation": summary.apiObject])
        } catch let error as ConversationStore.StoreError {
            let status: Int
            switch error {
            case .notFound: status = 404
            case .archived, .notArchived, .workdirMissing: status = 409
            case .invalidWorkdir: status = 400
            }
            return .json(status, "Error", ["success": false, "error": error.localizedDescription])
        } catch {
            return .json(500, "Internal Server Error", ["success": false, "error": "\(error)"])
        }
    }

    private static func conversationDeleteResponse(_ id: String) -> HTTPResponse {
        do {
            try ConversationStore.shared.delete(id: id)
            return .json(200, "OK", ["success": true])
        } catch let error as ConversationStore.StoreError {
            let status: Int
            switch error {
            case .notFound: status = 404
            case .archived, .notArchived, .workdirMissing, .invalidWorkdir: status = 409
            }
            return .json(status, "Error", ["success": false, "error": error.localizedDescription])
        } catch {
            return .json(500, "Internal Server Error", ["success": false, "error": "\(error)"])
        }
    }

    private static func conversationActivateResponse(_ id: String) -> HTTPResponse {
        let store = ConversationStore.shared
        guard let conv = store.get(id) else {
            return .json(404, "Not Found", ["success": false, "error": "conversation not found"])
        }
        if conv.archived {
            return .json(409, "Conflict", ["success": false, "error": "conversation is archived — restore it first"])
        }
        store.setActiveConversation(id)
        return .json(200, "OK", ["success": true, "conversation": store.get(id)?.apiObject ?? conv.apiObject])
    }
}
