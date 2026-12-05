#!/usr/bin/env node
// 桌面端版本一致性检查：tauri.conf.json / Cargo.toml / package.json /（可选）git tag。
//
// 为什么必须有这一步：Tauri updater 用 `tauri.conf.json` 的 version 与 manifest 的
// version 比较。四处版本一旦不一致，客户端会「永远认为有新版本」或「永远看不到新版本」，
// 而且构建本身完全不会报错 —— 只能靠 CI 拦住。
//
// 用法：
//   node Scripts/check-desktop-version.mjs            # 只查三份文件
//   node Scripts/check-desktop-version.mjs v0.2.0     # 同时校验 tag（CI 里传 GITHUB_REF_NAME）
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const desktop = join(root, "Sources", "BrewPingwinDesktop");

function readJson(path) {
  return JSON.parse(readFileSync(path, "utf8"));
}

function cargoVersion(path) {
  const text = readFileSync(path, "utf8");
  // 只看 [package] 段里的 version，避免误取某个依赖行的 version
  const pkg = text.split(/^\[/m).find((chunk) => chunk.startsWith("package]"));
  if (!pkg) throw new Error(`Cargo.toml 缺少 [package] 段：${path}`);
  const m = pkg.match(/^\s*version\s*=\s*"([^"]+)"/m);
  if (!m) throw new Error(`Cargo.toml 的 [package] 缺少 version：${path}`);
  return m[1];
}

const sources = [
  ["tauri.conf.json", readJson(join(desktop, "src-tauri", "tauri.conf.json")).version],
  ["Cargo.toml", cargoVersion(join(desktop, "src-tauri", "Cargo.toml"))],
  ["package.json", readJson(join(desktop, "package.json")).version],
];

const tag = process.argv[2]?.trim();
// 桌面端正式发布 tag 形如 `desktop-v0.2.0`（与旧 Swift 版的 `v1.0.0` 分开，
// 避免两个发布工作流抢同一个 Release）；也接受不带前缀的 `v0.2.0`。
const expected = tag ? tag.replace(/^desktop-/, "").replace(/^v/, "") : null;

let failed = false;
console.log("桌面端版本一致性：");
for (const [name, version] of sources) {
  const ok = expected ? version === expected : true;
  console.log(`  ${ok ? "✓" : "✗"} ${name.padEnd(14)} ${version}${expected && !ok ? `  (期望 ${expected})` : ""}`);
  if (!ok) failed = true;
}
if (!expected) {
  const unique = new Set(sources.map(([, v]) => v));
  if (unique.size !== 1) {
    console.error(`✗ 三份文件版本不一致：${[...unique].join(" / ")}`);
    failed = true;
  }
}
if (failed) {
  console.error(
    "\n版本必须四处一致（tauri.conf.json / Cargo.toml / package.json / git tag）。\n" +
      "桌面端正式发布 tag 规则：desktop-vX.Y.Z（旧 Swift 版继续用 vX.Y.Z）。\n" +
      "Tauri updater 只比较 tauri.conf.json 的 version 与 latest.json 的 version。",
  );
  process.exit(1);
}
console.log("✓ 版本一致");
