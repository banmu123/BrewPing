import XCTest

@testable import BrewPingCore

final class DeviceCredentialTests: XCTestCase {
  func testOtherInstanceCannotAcceptOrResurrectRevokedCredentials() throws {
    let directory = temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: directory) }
    let file = directory.appendingPathComponent("pairing.json")
    let owner = PairingStore(fileURL: file)
    let device = try pair(owner, name: "A")
    let stale = PairingStore(fileURL: file)
    XCTAssertTrue(try owner.revokeDevice(try XCTUnwrap(device["credentialId"] as? String)))
    assertDenied(
      stale.authorize(request(try XCTUnwrap(device["token"] as? String))), status: 401,
      error: "device revoked")
    _ = try pair(stale, name: "B")
    let reloaded = PairingStore(fileURL: file)
    assertDenied(
      reloaded.authorize(request(try XCTUnwrap(device["token"] as? String))), status: 401,
      error: "device revoked")
  }

  func testConcurrentInstancesPreserveEveryIssuedDevice() throws {
    let directory = temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: directory) }
    let file = directory.appendingPathComponent("pairing.json")
    let first = try DeviceCredentialStore(fileURL: file)
    let second = try DeviceCredentialStore(fileURL: file)
    let errors = LockedBox<[Error]>([])
    DispatchQueue.concurrentPerform(iterations: 2) { index in
      do {
        let store = index == 0 ? first : second
        for n in 0..<10 {
          _ = try store.issue(name: "Phone \(index)-\(n)", platform: "ios", address: nil)
        }
      } catch { errors.with { $0.append(error) } }
    }
    XCTAssertTrue(errors.value.isEmpty)
    XCTAssertEqual(try PairingStore(fileURL: file).pairedDevices().devices.count, 20)
  }

  func testManagementRejectsNetworkRelayAndForgedLocalHeaders() throws {
    let store = PairingStore(token: String(repeating: "a", count: 64))
    for peer in [nil, "127.0.0.1", "192.0.2.10"] as [String?] {
      for (method, path) in [
        ("GET", "/api/devices"), ("DELETE", "/api/devices/legacy"),
        ("POST", "/api/devices/revoke-all"),
      ] {
        let req = HTTPRequest(
          method: method, path: path, query: nil, body: Data(),
          headers: [
            "x-brewping-local-process": "true",
            "authorization": "Bearer " + String(repeating: "a", count: 64),
          ], remoteAddress: peer)
        XCTAssertEqual(HTTPAPI.devicesResponse(req, store: store).status, 403)
      }
    }
  }

  func testLocalManagementControlsRevocation() throws {
    let store = PairingStore(token: String(repeating: "a", count: 64))
    let device = try pair(store, name: "Phone")
    let id = try XCTUnwrap(device["credentialId"] as? String)
    let list = HTTPRequest(
      method: "GET", path: "/api/devices", query: nil, body: Data(), headers: [:],
      isLocalProcess: true)
    let response = HTTPAPI.devicesResponse(list, store: store)
    XCTAssertEqual(response.status, 200)
    XCTAssertFalse(String(decoding: response.body, as: UTF8.self).contains("secretHash"))
    let revoke = HTTPRequest(
      method: "DELETE", path: "/api/devices/" + id, query: nil, body: Data(), headers: [:],
      isLocalProcess: true)
    XCTAssertEqual(HTTPAPI.devicesResponse(revoke, store: store).status, 200)
    assertDenied(
      store.authorize(request(try XCTUnwrap(device["token"] as? String))), status: 401,
      error: "device revoked")
  }

  func testSharedAuthorizationVectorsAndSafeMetadata() throws {
    let fixtureURL = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
      .deletingLastPathComponent().appendingPathComponent("Fixtures/device-credentials-v2.json")
    let fixture = try XCTUnwrap(
      JSONSerialization.jsonObject(with: Data(contentsOf: fixtureURL)) as? [String: Any])
    let directory = temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: directory) }
    let file = directory.appendingPathComponent("pairing.json")
    try JSONSerialization.data(withJSONObject: fixture["store"]!).write(to: file)
    let store = try DeviceCredentialStore(fileURL: file)
    for vector in try XCTUnwrap(fixture["cases"] as? [[String: String]]) {
      let token = try XCTUnwrap(vector["token"])
      do {
        _ = try store.authorize(token, address: nil)
        XCTAssertEqual(vector["result"], "allowed")
      } catch let failure as DeviceCredentialStore.Failure {
        XCTAssertEqual(failure.rawValue, vector["result"])
      }
    }
    let snapshot = try JSONEncoder().encode(store.snapshot())
    XCTAssertFalse(String(decoding: snapshot, as: UTF8.self).contains("secretHash"))
    XCTAssertFalse(String(decoding: snapshot, as: UTF8.self).contains("token"))
    XCTAssertTrue(try store.rename("dev_00000001", name: "Roundtrip"))
    let written = try XCTUnwrap(
      JSONSerialization.jsonObject(with: Data(contentsOf: file)) as? [String: Any])
    let records = try XCTUnwrap(written["devices"] as? [[String: Any]])
    XCTAssertNotNil(records[0]["secretHash"])
    XCTAssertNil(records[0]["device"], "the shared v2 wire format is flat")
    let reloaded = try DeviceCredentialStore(fileURL: file)
    XCTAssertEqual(
      try reloaded.authorize("bp1.dev_00000001." + String(repeating: "A", count: 43), address: nil),
      "dev_00000001")
  }

  func testSelectiveRevocationSurvivesRestartAndDoesNotInvalidateAnotherDevice() throws {
    let directory = temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: directory) }
    let file = directory.appendingPathComponent("pairing.json")
    let store = PairingStore(fileURL: file)
    let a = try pair(store, name: "Phone A")
    let b = try pair(store, name: "Phone B")
    let id = try XCTUnwrap(a["credentialId"] as? String)
    XCTAssertTrue(try store.revokeDevice(id))
    XCTAssertTrue(try store.revokeDevice(id), "revoke is idempotent")
    XCTAssertFalse(try store.revokeDevice("dev_ffffffff"))
    let restarted = PairingStore(fileURL: file)
    assertDenied(
      restarted.authorize(request(try XCTUnwrap(a["token"] as? String))), status: 401,
      error: "device revoked")
    assertAllowed(restarted.authorize(request(try XCTUnwrap(b["token"] as? String))))
    XCTAssertTrue(
      try restarted.renameDevice(try XCTUnwrap(b["credentialId"] as? String), name: "Renamed"))
    XCTAssertEqual(try restarted.pairedDevices().devices.last?.name, "Renamed")
  }

  func testMigratesBothLegacyTimestampFormatsWithPrivateBackupAndExplicitLegacyRevocation() throws {
    for createdAt: Any in [0.0, "2026-01-01T00:00:00Z"] {
      let directory = temporaryDirectory()
      defer { try? FileManager.default.removeItem(at: directory) }
      let file = directory.appendingPathComponent("pairing.json")
      let token = "fake-legacy-token-for-migration-tests-only"
      let original = try JSONSerialization.data(withJSONObject: [
        "token": token, "createdAt": createdAt,
      ])
      try original.write(to: file)
      let store = PairingStore(fileURL: file)
      assertAllowed(store.authorize(request(token)))
      let newDevice = try pair(store, name: "New phone")
      XCTAssertTrue(try store.revokeDevice("legacy"))
      assertDenied(store.authorize(request(token)), status: 401, error: "device revoked")
      assertAllowed(store.authorize(request(try XCTUnwrap(newDevice["token"] as? String))))
      XCTAssertFalse(String(decoding: try Data(contentsOf: file), as: UTF8.self).contains(token))
      let backup = directory.appendingPathComponent("pairing.v1.bak")
      XCTAssertEqual(try Data(contentsOf: backup), original)
      for url in [file, backup] {
        let mode =
          try FileManager.default.attributesOfItem(atPath: url.path)[.posixPermissions] as? NSNumber
        XCTAssertEqual(mode?.intValue, 0o600)
      }
      let restarted = PairingStore(fileURL: file)
      assertDenied(restarted.authorize(request(token)), status: 401, error: "device revoked")
    }
  }

  func testCorruptStorageFailsClosedWithoutReplacingTheFile() throws {
    let directory = temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: directory) }
    let file = directory.appendingPathComponent("pairing.json")
    let original = Data("{broken".utf8)
    try original.write(to: file)
    let store = PairingStore(fileURL: file)
    assertDenied(
      store.authorize(request("fake-token")), status: 503, error: "credential storage unavailable")
    XCTAssertEqual(store.exchange(code: store.issuePairingCode()), .storageUnavailable)
    XCTAssertEqual(try Data(contentsOf: file), original)
  }

  func testFailedPersistenceDoesNotReportSuccessfulRevocation() throws {
    let directory = temporaryDirectory()
    defer { try? FileManager.default.removeItem(at: directory) }
    let live = directory.appendingPathComponent("live", isDirectory: true)
    let file = live.appendingPathComponent("pairing.json")
    let store = PairingStore(fileURL: file)
    let device = try pair(store, name: "Phone")
    let moved = directory.appendingPathComponent("moved", isDirectory: true)
    try FileManager.default.moveItem(at: live, to: moved)
    try Data().write(to: live)  // parent is now a file, making atomic persistence fail
    XCTAssertThrowsError(try store.revokeDevice(try XCTUnwrap(device["credentialId"] as? String)))
    assertDenied(
      store.authorize(request(try XCTUnwrap(device["token"] as? String))), status: 503,
      error: "credential storage unavailable")
    try FileManager.default.removeItem(at: live)
    try FileManager.default.moveItem(at: moved, to: live)
    assertAllowed(store.authorize(request(try XCTUnwrap(device["token"] as? String))))
  }

  func testDeviceLimitAndCapacityAfterRevocation() throws {
    let store = PairingStore(token: String(repeating: "a", count: 64))
    var first: [String: Any] = [:]
    for index in 0..<32 {
      let device = try pair(store, name: "Phone \(index)")
      if index == 0 { first = device }
    }
    XCTAssertEqual(store.exchange(code: store.issuePairingCode()), .deviceLimit)
    XCTAssertTrue(try store.revokeDevice(try XCTUnwrap(first["credentialId"] as? String)))
    _ = try pair(store, name: "Replacement")
    XCTAssertEqual(try store.pairedDevices().devices.filter { $0.revokedAt == nil }.count, 32)
  }

  func testNonceReplayIsScopedToCredentialAndRevokeAllInvalidatesOutstandingPairingCode() throws {
    let store = PairingStore(token: String(repeating: "a", count: 64))
    let a = try XCTUnwrap(pair(store, name: "A")["token"] as? String)
    let b = try XCTUnwrap(pair(store, name: "B")["token"] as? String)
    func write(_ token: String) -> HTTPRequest {
      HTTPRequest(
        method: "POST", path: "/api/message", query: nil, body: Data(),
        headers: [
          "authorization": "Bearer \(token)",
          "x-brewping-timestamp": "\(Date().timeIntervalSince1970)",
          "x-brewping-nonce": "same-client-generated-nonce",
        ])
    }
    assertAllowed(store.authorize(write(a)))
    assertDenied(store.authorize(write(a)), status: 401, error: "replayed nonce")
    assertAllowed(store.authorize(write(b)))
    let code = store.issuePairingCode()
    try store.revokeAllDevices()
    XCTAssertEqual(store.exchange(code: code), .invalidCode)
    assertDenied(store.authorize(request(a)), status: 401, error: "device revoked")
    assertDenied(store.authorize(request(b)), status: 401, error: "device revoked")
  }

  private func request(_ token: String) -> HTTPRequest {
    HTTPRequest(
      method: "GET", path: "/api/agents", query: nil, body: Data(),
      headers: ["authorization": "Bearer \(token)"])
  }
  private func temporaryDirectory() -> URL {
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(
      "brewping-credentials-\(UUID())", isDirectory: true)
    try! FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    return directory
  }
  private func assertAllowed(
    _ result: PairingStore.Decision, file: StaticString = #filePath, line: UInt = #line
  ) {
    if case .allowed = result {} else { XCTFail("expected allowed", file: file, line: line) }
  }
  private func assertDenied(
    _ result: PairingStore.Decision, status: Int, error: String, file: StaticString = #filePath,
    line: UInt = #line
  ) {
    guard case .denied(let actualStatus, let actualError) = result else {
      return XCTFail("expected denied", file: file, line: line)
    }
    XCTAssertEqual(actualStatus, status, file: file, line: line)
    XCTAssertEqual(actualError, error, file: file, line: line)
  }
  func testPairingIssuesIndependentCredentialsAndPreservesHostIdentity() throws {
    let store = PairingStore(token: String(repeating: "a", count: 64))
    let first = try pair(store, name: "Phone A")
    let second = try pair(store, name: "Phone B")
    XCTAssertNotEqual(first["token"] as? String, second["token"] as? String)
    XCTAssertNotNil(first["credentialId"] as? String)
    XCTAssertNotEqual(first["credentialId"] as? String, second["credentialId"] as? String)
    XCTAssertEqual(first["deviceId"] as? String, "host_test")
    XCTAssertEqual(second["deviceId"] as? String, "host_test")
  }

  private func pair(_ store: PairingStore, name: String) throws -> [String: Any] {
    let request = HTTPRequest(
      method: "POST", path: "/api/pair", query: nil,
      body: try JSONSerialization.data(withJSONObject: [
        "code": store.issuePairingCode(), "deviceName": name, "platform": "ios",
      ]),
      headers: [:], remoteAddress: "192.0.2.10")
    let response = HTTPAPI.pairResponse(
      request, store: store, deviceInfo: { ("host_test", "Test Mac") })
    XCTAssertEqual(response.status, 200)
    return try XCTUnwrap(JSONSerialization.jsonObject(with: response.body) as? [String: Any])
  }
}
