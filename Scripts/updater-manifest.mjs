#!/usr/bin/env node
// Tauri updater manifest（latest.json）工具：**分平台生成片段 → 汇总成一份**。
//
// 背景：CI 的 macOS / Windows 是两个 job。若两边各自往 GitHub Release 上传
// `latest.json`，后上传的会覆盖先上传的 —— 结果就是「Mac 能更新，Windows 永远
// 看不到更新」（或者反过来）。所以这里把流程拆成两步：
//   1) 各平台 job：`fragment` 模式，只产出 `{target, url, signature}`；
//   2) 汇总 job：`merge` 模式，把所有片段合成一份完整 manifest。
//
// 用法：
//   node Scripts/updater-manifest.mjs fragment \
//     --target darwin-aarch64 --artifact path/to/BrewPing.app.tar.gz \
//     --sig path/to/BrewPing.app.tar.gz.sig --tag v0.2.0 --out fragment.json
//
//   node Scripts/updater-manifest.mjs merge --dir fragments \
//     --version 0.2.0 --notes-file notes.md --out latest.json
//
// Manifest 结构（Tauri updater v2 契约）：
// {
//   "version": "0.2.0",
//   "notes": "...",
//   "pub_date": "2026-12-05T12:00:00Z",
//   "platforms": {
//     "darwin-aarch64": { "signature": "...", "url": "..." },
//     "windows-x86_64": { "signature": "...", "url": "..." }
//   }
// }
import { readFileSync, writeFileSync, readdirSync, existsSync, mkdirSync } from "node:fs";
import { basename, join, dirname } from "node:path";
import { createHash } from "node:crypto";

const REPO = "banmu123/BrewPing";

function arg(name, fallback = undefined) {
  const i = process.argv.indexOf(`--${name}`);
  if (i === -1) return fallback;
  const v = process.argv[i + 1];
  if (v === undefined || v.startsWith("--")) throw new Error(`--${name} 缺少值`);
  return v;
}

function fail(msg) {
  console.error(`✗ ${msg}`);
  process.exit(1);
}

/** 支持的平台标识必须与真实构建架构一致（Tauri 用 `{os}-{arch}`）。 */
const VALID_TARGETS = new Set([
  "darwin-aarch64",
  "darwin-x86_64",
  "windows-x86_64",
  "windows-aarch64",
  "linux-x86_64",
]);

function cmdFragment() {
  const target = arg("target");
  const artifact = arg("artifact");
  const sig = arg("sig");
  const tag = arg("tag");
  const out = arg("out");
  if (!target || !artifact || !sig || !tag || !out) {
    fail("fragment 需要 --target --artifact --sig --tag --out");
  }
  if (!VALID_TARGETS.has(target)) fail(`未知平台标识：${target}`);
  // tag 决定下载 URL，必须是我们认可的发布形态：桌面端 desktop-vX.Y.Z
  // （旧 Swift 版的 vX.Y.Z 不会走本脚本，但保留兼容以便手工补 manifest）
  if (!/^(desktop-)?v\d+\.\d+\.\d+$/.test(tag)) {
    fail(`非法 tag：${tag}（要求 desktop-vX.Y.Z）`);
  }
  if (!existsSync(artifact)) fail(`更新包不存在：${artifact}`);
  if (!existsSync(sig)) fail(`签名文件不存在：${sig}（构建时是否设置了 TAURI_SIGNING_PRIVATE_KEY？）`);

  const signature = readFileSync(sig, "utf8").trim();
  if (!signature) fail(`签名文件为空：${sig}`);

  const name = basename(artifact);
  const url = `https://github.com/${REPO}/releases/download/${tag}/${name}`;
  const fragment = {
    target,
    url,
    signature,
    artifact: name,
    sha256: createHash("sha256").update(readFileSync(artifact)).digest("hex"),
    generatedAt: new Date().toISOString(),
  };
  mkdirSync(dirname(out), { recursive: true });
  writeFileSync(out, JSON.stringify(fragment, null, 2));
  console.log(`✓ 片段已生成：${target} → ${out}`);
}

function cmdMerge() {
  const dir = arg("dir");
  const version = arg("version");
  const notesFile = arg("notes-file");
  const out = arg("out");
  const pubDate = arg("pub-date", new Date().toISOString().replace(/\.\d+Z$/, "Z"));
  if (!dir || !version || !out) fail("merge 需要 --dir --version --out");
  if (!existsSync(dir)) fail(`片段目录不存在：${dir}`);

  const fragments = readdirSync(dir)
    .filter((f) => f.endsWith(".json"))
    .map((f) => JSON.parse(readFileSync(join(dir, f), "utf8")));
  if (fragments.length === 0) fail(`目录里没有片段：${dir}`);

  const platforms = {};
  for (const f of fragments) {
    if (!f.target || !f.url || !f.signature) fail(`片段时间不完整：${JSON.stringify(f)}`);
    if (!VALID_TARGETS.has(f.target)) fail(`片段里有未知平台标识：${f.target}`);
    if (platforms[f.target]) fail(`同一平台出现两份片段：${f.target}（不要让多个 job 写同一个 target）`);
    platforms[f.target] = { signature: f.signature, url: f.url };
  }

  const notes = notesFile && existsSync(notesFile) ? readFileSync(notesFile, "utf8").trim() : "";
  const normalized = version.replace(/^desktop-/, "").replace(/^v/, "");
  const manifest = {
    version: normalized,
    notes: notes || `BrewPing ${normalized}`,
    pub_date: pubDate,
    platforms,
  };
  mkdirSync(dirname(out), { recursive: true });
  writeFileSync(out, JSON.stringify(manifest, null, 2));
  console.log(`✓ manifest 已生成：${out}`);
  console.log(`  平台：${Object.keys(platforms).join(", ")}`);
}

const mode = process.argv[2];
if (mode === "fragment") cmdFragment();
else if (mode === "merge") cmdMerge();
else fail("用法：updater-manifest.mjs <fragment|merge> ...");
