#!/usr/bin/env node
// Tauri 配置合并自检：**不签名、不打包**也能验证「正式发布最终会用哪套配置」。
//
// 为什么需要它：Tauri 的配置是三层叠加的
//   1. `tauri.conf.json`            —— 公共项
//   2. `tauri.<platform>.conf.json` —— 平台项（CLI 按当前平台自动加载）
//   3. `--config <file>`            —— 发布叠加（构建时显式传入，后者覆盖前者）
// 只在 JSON 里写了 override 但 CI 没传 `--config`，或者传了但顺序反了（平台配置
// 又把正式 Bundle ID 覆盖回 p0test），构建照样成功、包却是错的 —— 只能静态校验拦住。
//
// 本脚本按 Tauri 的合并语义（对象深合并、数组整体替换）复算三层配置，并断言：
//   · macOS 正式包：Bundle ID = com.brewping.desktop（**绝不能**是 p0test）、
//     app + dmg + updater 产物、最低系统 13.0、icns 图标；
//   · Windows 正式包：NSIS + MSI、安装目录可选（installMode=both）、中英语言、ico；
//   · 两者都开 createUpdaterArtifacts，且更新源固定、公钥字段存在；
//   · 测试构建（不叠加 release）仍用 p0test 隔离 ID。
//
// 用法：node Scripts/check-tauri-release-config.mjs [--verbose]
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const dir = join(root, "Sources", "BrewPingwinDesktop", "src-tauri");
const verbose = process.argv.includes("--verbose");

const readJson = (name) => JSON.parse(readFileSync(join(dir, name), "utf8"));

const PROD_ID = "com.brewping.desktop";
const TEST_ID = "com.brewping.desktop.p0test";

/** Tauri/JSON merge：对象递归合并，数组与标量整体替换。 */
function merge(base, overlay) {
  if (Array.isArray(overlay) || typeof overlay !== "object" || overlay === null) return overlay;
  const out = { ...(base && typeof base === "object" && !Array.isArray(base) ? base : {}) };
  for (const [k, v] of Object.entries(overlay)) {
    out[k] = merge(out[k], v);
  }
  return out;
}

const base = readJson("tauri.conf.json");
const mac = readJson("tauri.macos.conf.json");
const win = readJson("tauri.windows.conf.json");
const release = readJson("tauri.release.conf.json");

const resolvedMac = merge(merge(base, mac), release);
const resolvedWin = merge(merge(base, win), release);
// 测试构建（本地 / CI 冒烟）：只叠加平台配置，不叠加 release
const testMac = merge(base, mac);

const failures = [];
const warns = [];

function check(label, cond, detail = "") {
  if (cond) {
    if (verbose) console.log(`  ✓ ${label}`);
  } else {
    failures.push(`${label}${detail ? `（${detail}）` : ""}`);
    console.log(`  ✗ ${label}${detail ? `（${detail}）` : ""}`);
  }
}

function includes(list, value) {
  return Array.isArray(list) && list.includes(value);
}

// ─── macOS 正式包 ────────────────────────────────────────────────────────────
console.log("macOS 正式配置（base + tauri.macos + tauri.release）：");
check("Bundle ID 必须是正式 ID", resolvedMac.identifier === PROD_ID, `实际 ${resolvedMac.identifier}`);
check("不能使用 P0 测试 Bundle ID", resolvedMac.identifier !== TEST_ID);
check("bundle.active", resolvedMac.bundle?.active === true);
check("targets 含 .app", includes(resolvedMac.bundle?.targets, "app"));
check("targets 含 .dmg", includes(resolvedMac.bundle?.targets, "dmg"));
check("最低系统 13.0", resolvedMac.bundle?.macOS?.minimumSystemVersion === "13.0");
check("图标含 icon.icns", includes(resolvedMac.bundle?.icon, "icons/icon.icns"));
check("生成 updater 产物（createUpdaterArtifacts）", resolvedMac.bundle?.createUpdaterArtifacts === true);
// 平台配置里的 `signingIdentity: "-"` 是本地 ad-hoc 测试用的；正式构建由 CI 的
// APPLE_SIGNING_IDENTITY 覆盖（已实测：环境变量优先级高于配置文件）。
// 公证要求 hardened runtime —— release overlay 必须打开。
check("正式包开启 hardened runtime（公证前提）",
  resolvedMac.bundle?.macOS?.hardenedRuntime === true,
  `实际 ${resolvedMac.bundle?.macOS?.hardenedRuntime}`);
check("正式包签名身份不由 release overlay 写死",
  resolvedMac.bundle?.macOS?.signingIdentity === "-" || resolvedMac.bundle?.macOS?.signingIdentity === undefined);
// 产品决策（2026-12-13）：改用 macOS 原生红黄绿 ——
// `decorations: true` + `titleBarStyle: "Overlay"` + `hiddenTitle: true`。
// 不再要求"无边框自绘"；若回退到 decorations:false，这里会失败提醒改回原生。
{
  const win = resolvedMac.app?.windows?.[0] ?? {};
  check(
    "窗口使用原生 Overlay 标题栏（红黄绿）",
    win.decorations === true && win.titleBarStyle === "Overlay" && win.hiddenTitle === true,
    `实际 decorations=${win.decorations} titleBarStyle=${win.titleBarStyle} hiddenTitle=${win.hiddenTitle}`,
  );
}

// ─── Windows 正式包 ──────────────────────────────────────────────────────────
console.log("Windows 正式配置（base + tauri.windows + tauri.release）：");
check("Bundle ID 必须是正式 ID", resolvedWin.identifier === PROD_ID, `实际 ${resolvedWin.identifier}`);
check("targets 含 NSIS", includes(resolvedWin.bundle?.targets, "nsis"));
check("targets 含 MSI（保留既有发布策略）", includes(resolvedWin.bundle?.targets, "msi"));
check("安装目录可选（installMode=both）", resolvedWin.bundle?.windows?.nsis?.installMode === "both");
check("中文安装语言", includes(resolvedWin.bundle?.windows?.nsis?.languages, "SimpChinese"));
check("英文安装语言", includes(resolvedWin.bundle?.windows?.nsis?.languages, "English"));
check("语言选择器开启", resolvedWin.bundle?.windows?.nsis?.displayLanguageSelector === true);
check("图标含 icon.ico", includes(resolvedWin.bundle?.icon, "icons/icon.ico"));
check("生成 updater 产物（createUpdaterArtifacts）", resolvedWin.bundle?.createUpdaterArtifacts === true);

// ─── 更新器（两端共用） ─────────────────────────────────────────────────────
console.log("更新器配置（两端共用）：");
const updater = resolvedMac.plugins?.updater ?? {};
const endpoints = Array.isArray(updater.endpoints) ? updater.endpoints : [];
check("endpoints 非空", endpoints.length > 0);
check(
  "endpoint 指向 GitHub Releases 的 latest.json",
  endpoints.some((u) => typeof u === "string" && u.includes("/releases/latest/download/latest.json")),
  endpoints.join(", "),
);
check("更新地址里不含模板变量（固定源）", !endpoints.some((u) => u.includes("{{")));
check("window 安装模式为 passive", updater.windows?.installMode === "passive");
check("pubkey 字段存在且为字符串", typeof updater.pubkey === "string");
if (typeof updater.pubkey === "string" && updater.pubkey.trim() === "") {
  warns.push(
    "plugins.updater.pubkey 为空：正式发布前必须填入（否则客户端始终 unsupported，不会被假装可用）",
  );
}

// ─── 测试构建隔离 ────────────────────────────────────────────────────────────
console.log("测试构建（不叠加 release，必须隔离）：");
check("测试包 Bundle ID 不同于正式 ID", testMac.identifier === TEST_ID, `实际 ${testMac.identifier}`);
check("测试构建不生成 updater 产物", testMac.bundle?.createUpdaterArtifacts !== true);

if (warns.length) {
  for (const w of warns) console.log(`  ! ${w}`);
}

if (failures.length) {
  console.error(`\n✗ ${failures.length} 项配置不符合发布要求：`);
  for (const f of failures) console.error(`  - ${f}`);
  process.exit(1);
}
console.log("\n✓ 解析后的发布配置符合预期（macOS / Windows）");
