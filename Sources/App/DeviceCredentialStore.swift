import CryptoKit
import Darwin
import Foundation

/// Owner-visible metadata. Secrets and hashes never cross this interface.
public struct PairedDevice: Codable, Identifiable {
  public let id: String
  public var name: String
  public let platform: String
  public let createdAt: Date
  public var lastSeenAt: Date
  public var lastAddress: String?
  public var revokedAt: Date?
}

public struct PairedDevicesSnapshot: Codable {
  public let devices: [PairedDevice]
  public let legacy: Legacy?

  public struct Legacy: Codable {
    public let createdAt: Date
    public let revokedAt: Date?
  }
}

/// Cooperating instances lock and reload the shared store before making authority decisions.
final class DeviceCredentialStore {
  enum Failure: String, Error {
    case invalidToken = "invalid_token"
    case deviceRevoked = "device_revoked"
    case deviceLimit = "device_limit"
    case invalidMetadata = "invalid_device_metadata"
    case storageUnavailable = "credential_storage_unavailable"

    var message: String { rawValue.replacingOccurrences(of: "_", with: " ") }
  }

  struct Issued {
    let id: String
    let token: String
  }

  private struct Record: Codable {
    var device: PairedDevice
    let secretHash: String
    private enum CodingKeys: String, CodingKey { case secretHash }
    init(device: PairedDevice, secretHash: String) {
      self.device = device
      self.secretHash = secretHash
    }
    init(from decoder: Decoder) throws {
      device = try PairedDevice(from: decoder)
      secretHash = try decoder.container(keyedBy: CodingKeys.self).decode(
        String.self, forKey: .secretHash)
    }
    func encode(to encoder: Encoder) throws {
      try device.encode(to: encoder)
      var container = encoder.container(keyedBy: CodingKeys.self)
      try container.encode(secretHash, forKey: .secretHash)
    }
  }
  private struct Legacy: Codable {
    let secretHash: String
    let createdAt: Date
    var revokedAt: Date?
  }
  private struct Stored: Codable {
    var version = 2
    var devices: [Record] = []
    var legacy: Legacy?
  }

  private let lock = NSLock()
  private let fileURL: URL?
  private let clock: () -> Date
  private var stored: Stored
  private var lastPersistedSeenAt: Date

  init(fileURL: URL, clock: @escaping () -> Date = Date.init) throws {
    self.fileURL = fileURL
    self.clock = clock
    lastPersistedSeenAt = clock()
    stored = Stored()
    try Self.withFileLock(fileURL) {
      if FileManager.default.fileExists(atPath: fileURL.path) {
        let data = try Data(contentsOf: fileURL)
        let object = try JSONSerialization.jsonObject(with: data) as? [String: Any]
        if object?["version"] != nil {
          stored = try Self.decodeV2(data)
        } else {
          guard let token = object?["token"] as? String, token.utf8.count >= 32 else {
            throw Failure.storageUnavailable
          }
          let createdAt: Date
          if let date = object?["createdAt"] as? Double {
            // Swift's original JSONEncoder used seconds since 2001.
            createdAt = Date(timeIntervalSinceReferenceDate: date)
          } else if let text = object?["createdAt"] as? String,
            let date = ISO8601DateFormatter().date(from: text)
          {
            createdAt = date
          } else {
            throw Failure.storageUnavailable
          }
          stored = Stored(legacy: Legacy(secretHash: Self.hash(token), createdAt: createdAt))
          let backup = fileURL.deletingLastPathComponent().appendingPathComponent("pairing.v1.bak")
          if !FileManager.default.fileExists(atPath: backup.path) {
            try Self.writePrivate(data, to: backup)
          }
          try persist(stored)
        }
      } else {
        stored = Stored()
        try persist(stored)
      }
    }
  }

  /// Test-only legacy fixture, with no access to the user's pairing file.
  init(legacyToken: String, clock: @escaping () -> Date = Date.init) {
    fileURL = nil
    self.clock = clock
    lastPersistedSeenAt = clock()
    stored = Stored(legacy: Legacy(secretHash: Self.hash(legacyToken), createdAt: clock()))
  }

  func issue(name: String, platform: String, address: String?) throws -> Issued {
    return try transaction {
      guard Self.validName(name), !platform.isEmpty, platform.utf8.count <= 32,
        !platform.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) })
      else {
        throw Failure.invalidMetadata
      }
      let now = clock()
      var next = stored
      next.devices.removeAll {
        $0.device.revokedAt.map { now.timeIntervalSince($0) >= 7 * 86400 } ?? false
      }
      guard next.devices.filter({ $0.device.revokedAt == nil }).count < 32 else {
        throw Failure.deviceLimit
      }
      var id: String
      repeat {
        id =
          "dev_" + UUID().uuidString.replacingOccurrences(of: "-", with: "").prefix(8).lowercased()
      } while next.devices.contains(where: { $0.device.id == id })
      let bytes = (0..<32).map { _ in UInt8.random(in: .min ... .max) }
      let secret = Data(bytes).base64EncodedString().replacingOccurrences(of: "+", with: "-")
        .replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "")
      let device = PairedDevice(
        id: id, name: name, platform: platform, createdAt: now,
        lastSeenAt: now, lastAddress: address)
      next.devices.append(Record(device: device, secretHash: Self.hash(secret)))
      try commit(next)
      return Issued(id: id, token: "bp1.\(id).\(secret)")
    }
  }

  /// Returns an identity for nonce scoping, after checking the complete secret.
  func authorize(_ token: String, address: String?) throws -> String {
    return try transaction {
      if token.hasPrefix("bp1.") {
        let parts = token.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 3, Self.validID(String(parts[1])), parts[2].utf8.count == 43 else {
          throw Failure.invalidToken
        }
        let id = String(parts[1])
        let index = stored.devices.firstIndex(where: { $0.device.id == id })
        let expected =
          index.map { stored.devices[$0].secretHash }
          ?? ("sha256:" + String(repeating: "0", count: 64))
        guard Self.matches(String(parts[2]), expected), let index else {
          throw Failure.invalidToken
        }
        guard stored.devices[index].device.revokedAt == nil else { throw Failure.deviceRevoked }
        let now = clock()
        var next = stored
        next.devices[index].device.lastSeenAt = max(now, next.devices[index].device.lastSeenAt)
        next.devices[index].device.lastAddress = address
        if now.timeIntervalSince(lastPersistedSeenAt) >= 60 {
          try commit(next)
          lastPersistedSeenAt = now
        } else {
          stored = next
        }
        return id
      }
      guard let legacy = stored.legacy, Self.matches(token, legacy.secretHash) else {
        throw Failure.invalidToken
      }
      guard legacy.revokedAt == nil else { throw Failure.deviceRevoked }
      return "legacy"
    }
  }

  func snapshot() throws -> PairedDevicesSnapshot {
    return try transaction {
      return PairedDevicesSnapshot(
        devices: stored.devices.map(\.device),
        legacy: stored.legacy.map { .init(createdAt: $0.createdAt, revokedAt: $0.revokedAt) })
    }
  }

  @discardableResult
  func revoke(_ id: String) throws -> Bool {
    return try transaction {
      var next = stored
      if id == "legacy" {
        guard next.legacy != nil else { return false }
        if next.legacy?.revokedAt != nil { return true }
        next.legacy?.revokedAt = clock()
      } else {
        guard let index = next.devices.firstIndex(where: { $0.device.id == id }) else {
          return false
        }
        if next.devices[index].device.revokedAt != nil { return true }
        next.devices[index].device.revokedAt = clock()
      }
      try commit(next)
      return true
    }
  }

  @discardableResult
  func rename(_ id: String, name: String) throws -> Bool {
    return try transaction {
      guard Self.validName(name) else { throw Failure.invalidMetadata }
      guard let index = stored.devices.firstIndex(where: { $0.device.id == id }) else {
        return false
      }
      var next = stored
      next.devices[index].device.name = name
      try commit(next)
      return true
    }
  }

  func revokeAll() throws {
    return try transaction {
      var next = stored
      let now = clock()
      for index in next.devices.indices where next.devices[index].device.revokedAt == nil {
        next.devices[index].device.revokedAt = now
      }
      if next.legacy?.revokedAt == nil { next.legacy?.revokedAt = now }
      try commit(next)
    }
  }

  private static func decodeV2(_ data: Data) throws -> Stored {
    let decoder = JSONDecoder()
    decoder.dateDecodingStrategy = .iso8601
    let decoded = try decoder.decode(Stored.self, from: data)
    guard decoded.version == 2,
      Set(decoded.devices.map { $0.device.id }).count == decoded.devices.count,
      decoded.devices.filter({ $0.device.revokedAt == nil }).count <= 32,
      decoded.devices.allSatisfy({ Self.validID($0.device.id) && Self.validHash($0.secretHash) }),
      decoded.legacy.map({ Self.validHash($0.secretHash) }) ?? true
    else {
      throw Failure.storageUnavailable
    }
    return decoded
  }

  private func transaction<T>(_ operation: () throws -> T) throws -> T {
    lock.lock()
    defer { lock.unlock() }
    guard let fileURL else { return try operation() }
    return try Self.withFileLock(fileURL) {
      var latest = try Self.decodeV2(Data(contentsOf: fileURL))
      // Retain unflushed observations, never cached authorization or revocation state.
      for index in latest.devices.indices {
        if let cached = stored.devices.first(where: {
          $0.device.id == latest.devices[index].device.id
            && $0.secretHash == latest.devices[index].secretHash
        }),
          cached.device.lastSeenAt > latest.devices[index].device.lastSeenAt
        {
          latest.devices[index].device.lastSeenAt = cached.device.lastSeenAt
          latest.devices[index].device.lastAddress = cached.device.lastAddress
        }
      }
      stored = latest
      if let modified = try FileManager.default.attributesOfItem(atPath: fileURL.path)[
        .modificationDate] as? Date
      {
        lastPersistedSeenAt = modified
      }
      return try operation()
    }
  }

  private static func withFileLock<T>(_ url: URL, operation: () throws -> T) throws -> T {
    let directory = url.deletingLastPathComponent()
    try FileManager.default.createDirectory(
      at: directory, withIntermediateDirectories: true,
      attributes: [.posixPermissions: 0o700])
    // Lock a stable sidecar: the JSON file itself is replaced atomically.
    let fd = open(directory.appendingPathComponent(".pairing.lock").path, O_CREAT | O_RDWR, 0o600)
    guard fd >= 0 else { throw Failure.storageUnavailable }
    defer { close(fd) }
    guard flock(fd, LOCK_EX) == 0 else { throw Failure.storageUnavailable }
    defer { _ = flock(fd, LOCK_UN) }
    return try operation()
  }

  private func commit(_ next: Stored) throws {
    try persist(next)
    stored = next
  }

  private func persist(_ next: Stored) throws {
    guard let fileURL else { return }
    let encoder = JSONEncoder()
    encoder.dateEncodingStrategy = .iso8601
    encoder.outputFormatting = [.sortedKeys, .prettyPrinted]
    try Self.writePrivate(encoder.encode(next), to: fileURL)
  }

  private static func writePrivate(_ data: Data, to url: URL) throws {
    let directory = url.deletingLastPathComponent()
    try FileManager.default.createDirectory(
      at: directory, withIntermediateDirectories: true,
      attributes: [.posixPermissions: 0o700])
    let temporary = directory.appendingPathComponent(".pairing-\(UUID().uuidString).tmp")
    defer { try? FileManager.default.removeItem(at: temporary) }
    let fd = open(temporary.path, O_WRONLY | O_CREAT | O_EXCL, 0o600)
    guard fd >= 0 else { throw Failure.storageUnavailable }
    let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
    do {
      try handle.write(contentsOf: data)
      try handle.synchronize()
      try handle.close()
      guard Darwin.rename(temporary.path, url.path) == 0 else { throw Failure.storageUnavailable }
    } catch {
      try? handle.close()
      throw Failure.storageUnavailable
    }
  }

  private static func hash(_ secret: String) -> String {
    "sha256:" + SHA256.hash(data: Data(secret.utf8)).map { String(format: "%02x", $0) }.joined()
  }
  private static func matches(_ secret: String, _ hash: String) -> Bool {
    let lhs = Array(Self.hash(secret).utf8)
    let rhs = Array(hash.utf8)
    guard lhs.count == rhs.count else { return false }
    var difference: UInt8 = 0
    for index in lhs.indices { difference |= lhs[index] ^ rhs[index] }
    return difference == 0
  }
  private static func validID(_ id: String) -> Bool {
    id.utf8.count == 12 && id.range(of: "^dev_[a-f0-9]{8}$", options: .regularExpression) != nil
  }
  private static func validHash(_ hash: String) -> Bool {
    hash.utf8.count == 71
      && hash.range(of: "^sha256:[a-f0-9]{64}$", options: .regularExpression) != nil
  }
  private static func validName(_ name: String) -> Bool {
    !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && name.utf8.count <= 128
      && !name.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) })
  }
}
