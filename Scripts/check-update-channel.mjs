#!/usr/bin/env node
// 更新渠道隔离的**静态门禁**：防止「tag 前缀分开」被误当成「渠道已经隔离」。
//
// GitHub 的 `/releases/latest` 是**全仓库共享**的，不按 tag 前缀区分。
// 因此必须同时满足：
//   1. Tauri 发布显式 `--latest=true`（只有桌面正式版能成为 Latest）；
//   2. SwiftUI 发布显式 `make_latest: false`（不再抢占 Latest）；
//   3. 发布后校验 `/releases/latest` 的 tag 是 desktop-v* 且含 latest.json；
//   4. updater 端点固定为 releases/latest，manifest 工具拒绝非 desktop-v tag；
//   5. Draft / Prerelease 不会成为 Stable 源。
//
// 用法：node Scripts/check-update-channel.mjs
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const read = (p) => readFileSync(join(root, p), "utf8");

const desktop = read(".github/workflows/release-desktop.yml");
const legacy = read(".github/workflows/release-mac.yml");
const manifest = read("Scripts/updater-manifest.mjs");
const config = JSON.parse(read("Sources/BrewPingwinDesktop/src-tauri/tauri.conf.json"));

const failures = [];
function check(label, ok, detail = "") {
  console.log(`  ${ok ? "✓" : "✗"} ${label}${!ok && detail ? `（${detail}）` : ""}`);
  if (!ok) failures.push(label);
}

console.log("Tauri Stable 更新渠道隔离检查：");
const endpoints = config.plugins?.updater?.endpoints ?? [];
check(
  "updater 端点固定在 releases/latest/download/latest.json",
  endpoints.includes("https://github.com/banmu123/BrewPing/releases/latest/download/latest.json"),
  endpoints.join(", "),
);
check("Tauri 发布显式 --latest=true", desktop.includes("--latest=true"));
check("Tauri 发布显式 --prerelease=false", desktop.includes("--prerelease=false"));
check("Tauri 发布前先上传 manifest（draft 不提前解除）",
  desktop.indexOf("gh release upload \"$TAG\" dist/latest.json") < desktop.indexOf("gh release edit \"$TAG\" --draft=false"));
check("发布后校验 Latest Release 归属", desktop.includes("Verify Stable update channel") && desktop.includes("desktop-v*)"));
check("发布后校验 latest.json 资产存在", desktop.includes("grep -qx 'latest.json'"));
check("Tauri 构建 checkout 目标 tag（不是 dispatch ref）",
  desktop.includes("ref: ${{ steps.resolve.outputs.tag }}") && desktop.includes("Assert target SHA"));
check("SwiftUI 发布显式 make_latest: false", /make_latest:\s*false/.test(legacy));
check("manifest 工具只接受 desktop-v* tag", manifest.includes("^desktop-v(0|[1-9]"));
check("manifest 工具要求双平台齐全", manifest.includes('"darwin-aarch64", "windows-x86_64"'));
check("manifest 工具拒绝重复片段", manifest.includes("同一平台出现两份片段"));

if (failures.length) {
  console.error(`\n✗ ${failures.length} 项渠道隔离检查失败：${failures.join(" / ")}`);
  process.exit(1);
}
console.log("\n✓ Tauri / SwiftUI 更新渠道隔离配置成立（仍需真实 Release 验证 Latest 指针）");
