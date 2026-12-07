import XCTest
@testable import BrewPingCore

// P1.1 审批完整性：四条入口共用同一套门卫规则。
// 这里覆盖 macOS 侧的「判定 → pending DTO → 终态关联」纯逻辑，
// 不启动 Agent、不触碰真实 ApprovalGate 状态文件。

final class ApprovalIntegrityTests: XCTestCase {

    private var tempFiles: [URL] = []

    override func tearDown() {
        for url in tempFiles {
            try? FileManager.default.removeItem(at: url)
        }
        tempFiles.removeAll()
        super.tearDown()
    }

    private func makeGate(
        pendingTTL: TimeInterval = 300,
        outcomeTTL: TimeInterval = 900
    ) -> ApprovalGate {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("brewping-integrity-\(UUID().uuidString).json")
        tempFiles.append(url)
        return ApprovalGate(fileURL: url, pendingTTL: pendingTTL, outcomeTTL: outcomeTTL)
    }

    private func pendingID(
        _ gate: ApprovalGate,
        text: String = "rm -rf /tmp/x",
        mode: ApprovalMode = .safe,
        conversationID: String? = "conv_a"
    ) -> String {
        switch gate.check(text: text, mode: mode, conversationID: conversationID) {
        case .pending(let approval): return approval.id
        case .allow:
            XCTFail("期望 pending，实际放行：\(text)")
            return ""
        }
    }

    // MARK: 四档语义

    func testSafeModeAllowsPlainCommand() {
        let gate = makeGate()
        if case .pending = gate.check(text: "echo hello", mode: .safe) {
            XCTFail("safe 档普通命令必须直接放行")
        }
    }

    func testSafeModePendsSudoAndKeepsConversation() {
        let gate = makeGate()
        guard case .pending(let approval) = gate.check(
            text: "sudo rm -rf /tmp/x", mode: .safe, conversationID: "conv_a"
        ) else {
            return XCTFail("safe 档 sudo 命令必须挂起")
        }
        XCTAssertEqual(approval.conversationID, "conv_a")
        XCTAssertEqual(approval.text, "sudo rm -rf /tmp/x")
        XCTAssertFalse(approval.reasons.isEmpty)
    }

    func testAskAllPendsPlainCommandAndAutoAllowsDanger() {
        let gate = makeGate()
        guard case .pending(let approval) = gate.check(
            text: "echo hello", mode: .askAll, conversationID: "conv_b"
        ) else {
            XCTFail("askAll 档任何命令都必须挂起")
            return
        }
        XCTAssertEqual(approval.reasons.first?.code, "ask_all")
        if case .pending = gate.check(text: "sudo reboot", mode: .auto) {
            XCTFail("auto 档危险命令按既有语义放行")
        }
    }

    func testAlwaysApproveOnlyWhitelistsKnownCodes() {
        let gate = makeGate()
        let id = pendingID(gate, text: "sudo reboot")
        // DangerPattern 的 code 是已知集合；未知 code 不应进入白名单。
        let resolution = gate.decide(id: id, action: "always_approve")
        XCTAssertNotNil(resolution)
        XCTAssertTrue(resolution!.reasonCodes.allSatisfy { DangerPattern.knownCodes.contains($0) })
    }

    // MARK: 终态 / 幂等

    func testSecondApproveIsNoOpAndDoesNotCreateAnotherOutcome() {
        let gate = makeGate()
        let id = pendingID(gate)
        XCTAssertNotNil(gate.decide(id: id, action: "approve"))
        XCTAssertNil(gate.decide(id: id, action: "approve"), "重复批准必须被拒绝")
        XCTAssertEqual(gate.outcome(id: id)?.status, .approved)
        XCTAssertNil(gate.outcome(id: id)?.commandID)
    }

    func testExpiredApprovalNeverExecutes() {
        let gate = makeGate(pendingTTL: 0.01)
        let id = pendingID(gate)
        Thread.sleep(forTimeInterval: 0.05)
        XCTAssertNil(gate.decide(id: id, action: "approve"))
        guard case .resolved(let outcome) = gate.snapshot(id: id) else {
            return XCTFail("TTL 之后必须有明确 expired 终态")
        }
        XCTAssertEqual(outcome.status, .expired)
        XCTAssertNil(outcome.commandID)
    }

    func testDenyAndFailedAreTerminal() {
        let gate = makeGate()
        let deniedID = pendingID(gate)
        XCTAssertNotNil(gate.decide(id: deniedID, action: "deny"))
        XCTAssertEqual(gate.outcome(id: deniedID)?.status, .denied)

        let failedID = pendingID(gate, text: "sudo reboot")
        XCTAssertNil(gate.decide(id: failedID, action: "nonsense"))
        XCTAssertEqual(gate.outcome(id: failedID)?.status, .failed)
    }

    // MARK: pending DTO / 关联

    func testPendingDTOCarriesTextReasonsConversationAndExpiry() {
        let gate = makeGate()
        guard case .pending(let approval) = gate.check(
            text: "sudo rm -rf /tmp/x", mode: .safe, conversationID: "conv_z"
        ) else {
            return XCTFail("期望 pending")
        }
        let dto = DesktopCommands.pendingDTO(from: approval, gate: gate)
        XCTAssertEqual(dto.approvalID, approval.id)
        XCTAssertEqual(dto.conversationID, "conv_z")
        XCTAssertEqual(dto.text, "sudo rm -rf /tmp/x")
        XCTAssertFalse(dto.reasons.isEmpty)
        XCTAssertEqual(dto.expiresAt.timeIntervalSince(approval.createdAt), 300, accuracy: 0.001)
    }

    func testApprovalOutcomeMapsToRealCommandID() {
        let gate = makeGate()
        let id = pendingID(gate)
        _ = gate.decide(id: id, action: "approve")
        gate.attachCommand(id: id, commandID: "cmd_real_1", conversationID: "conv_a")
        let decision = DesktopCommands.decision(from: gate.outcome(id: id)!)
        XCTAssertEqual(decision.status, "approved")
        XCTAssertEqual(decision.commandID, "cmd_real_1")
        XCTAssertEqual(decision.conversationID, "conv_a")
    }

    func testDesktopCardOnlyRunsAfterApprovedWithCommandID() {
        let reasons = [DesktopDangerReason(code: "sudo", detail: "sudo")]
        let card = DesktopApprovalCard(
            approvalID: "apv_1", conversationID: "conv_a", text: "sudo reboot",
            reasons: reasons, expiresAt: Date()
        )
        XCTAssertTrue(card.isAwaiting)
        XCTAssertFalse(card.canEnterRunning)

        var denied = card
        denied.status = "denied"
        XCTAssertTrue(denied.isTerminal)
        XCTAssertFalse(denied.canEnterRunning)

        var approved = card
        approved.status = "approved"
        XCTAssertFalse(approved.canEnterRunning, "没有 commandId 不能进入执行态")
        approved.commandID = "cmd_1"
        XCTAssertTrue(approved.canEnterRunning)
    }
}
