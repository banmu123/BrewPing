# Device credentials and revocation

New pairings receive independent bearer credentials. The desktop owner can revoke one device without disconnecting the others. This implements the desktop slices of the [authorization design](design/BrewPing-设备授权与撤销方案.md); it does not implement the separate TLS proposal.

## Owner workflow

Open **Settings → Pairing → Authorized devices** on macOS or Windows. The list shows names, platforms, last activity and revocation status. Revoking access requires confirmation. A successful response means the new state was persisted; a failed write remains an error and does not optimistically mark a device revoked. Refreshing the list cannot erase a failed mutation or restore an older authorization snapshot.

Old installations show a separate **Legacy shared token** entry. Revoking this entry disconnects every client still using that token. It is never revoked automatically during migration. **Revoke all access** also invalidates an outstanding pairing code.

Removing a computer from a phone only deletes its local entry; it does not revoke desktop-side access. Existing phone/watch clients continue using the opaque bearer string and their existing 401/re-pair flow. The design's richer mobile credential metadata and reason-specific messages remain follow-up work.

## Wire and storage contract

- `/api/pair` retains `token`, `deviceId`, and `deviceName`, adding `credentialId`. `deviceId` still identifies the **desktop host**, including for relay routing.
- New tokens are `bp1.<credentialId>.<secret>`. The secret is 32 bytes from the OS random source, encoded as unpadded base64url. It is returned once; only its SHA-256 digest is stored.
- The v2 JSON store has flat device records (metadata plus `secretHash`) and an optional `legacy` record. Swift and Rust consume the same [conformance fixture](../Tests/Fixtures/device-credentials-v2.json).
- SHA-256 uses CryptoKit on macOS and RustCrypto on Rust. Swift digest comparison examines every byte; Rust uses `subtle` for comparison. No custom cipher or key-exchange scheme is introduced.
- Cooperating instances take an OS file lock on `.pairing.lock`, reload current authority before reads/mutations, and replace the JSON file atomically after the temporary file is flushed. A stale instance cannot accept or overwrite a revocation; concurrent issuers cannot lose each other's records. Rust uses the standard-library file-lock API (Rust 1.89+). New files and backups are created with mode `0600` on Unix. Windows retains the existing user-profile ACL model; DPAPI is not added.
- A v1 file is backed up once as `pairing.v1.bak`, then migrated. Both Swift's original numeric `createdAt` and Rust's ISO8601 date are accepted. Invalid or unreadable files are not silently replaced with new credentials; pairing/authentication report storage unavailable.
- A failed persistence operation does not claim successful pairing, revocation, or rename. The pairing code is consumed only after the issued credential is persisted.
- At most 32 active device credentials are allowed. Revoked entries are retained for seven days, then pruned during new pairing. Names are nonblank, control-free, and at most 128 UTF-8 bytes; platforms are nonempty, control-free, and at most 32 bytes.
- Last activity is monotonic, with at most one activity-only persistence per 60 seconds. Revocation writes are immediate. Existing nonce/time-window protection remains, with nonces scoped to the authenticated credential.

Stop older v1 receiver processes before upgrading: they do not implement the v2 store/locking contract. Restoring the v1 backup while downgrading restores the old shared-token state, not v2 revocation state. V2 never restores this backup automatically. Independent credentials issued after migration are not understood by an old server. Do not treat a downgrade as a way to preserve revocations; re-pair deliberately if rolling back.

## Management authority

`GET /api/devices`, `DELETE /api/devices/{id}`, `PATCH /api/devices/{id}`, and `POST /api/devices/revoke-all` require an explicit trusted **in-process** marker. A bearer token, loopback address, missing peer address, request header or JSON field cannot grant that authority. Relay requests stay untrusted.

The native desktop uses the same store directly (Swift) or through local Tauri commands (Windows). HTTP device lists never serialize secrets/hashes. A revoked credential returns 401 with `reason: "device_revoked"`; invalid secrets do not reveal a record's revoked state. Unknown IDs and known IDs with wrong secrets both return `invalid_token`, clarifying the proposal's conflicting `unknown_device`/no-enumeration requirements. Both paths hash and compare a secret; this is not a whole-request timing guarantee. Legacy and newly paired clients on other credentials are unaffected.

## Reproduce verification

```sh
swift build
swift test
python3 ios/Scripts/check_localization.py

cd Sources/BrewPingwinDesktop
npm ci
npm run build
cd src-tauri
cargo test --locked
```

Use **Windows** for the full Rust suite. On macOS, the portable feature checks run against the actual desktop library after building the frontend:

```sh
cargo check --locked --lib
cargo test --locked --lib services::pairing_store
cargo test --locked --lib services::device_credentials
cargo test --locked --lib device_management_rejects_network_and_forged_local_headers
cargo test --locked --lib selective_device_revocation_roundtrip
```

The UI check uses the actual React card and translations, real Chromium, and synthetic IPC. It tests confirmation/cancel, selective revoke, persistence errors surviving reads, pending/stale-response isolation, the legacy warning and Chinese rendering. It never opens an agent or a real pairing file.

Install Playwright temporarily in the frontend dependency directory without changing its manifest/lockfile, or provide `PLAYWRIGHT_MODULE` as an absolute path to an existing Playwright `index.mjs`. From the repository root:

```sh
# Optional one-time test tooling:
cd Sources/BrewPingwinDesktop
npm install --no-save --package-lock=false playwright
cd ../..
node Scripts/test-paired-devices-ui.mjs
```

`CHROMIUM_EXECUTABLE` can select an installed Chromium executable; `SCREENSHOT_DIR` optionally records English/Chinese screenshots. Native Windows runtime acceptance and mobile/watch device testing are separate from this browser component check. Native Windows CI, maintainer review, and upstream merge must be recorded separately from local passes.
