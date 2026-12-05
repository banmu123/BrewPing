#!/usr/bin/env node
// Tauri updater manifest（latest.json）工具：**分平台生成片段 → 汇总成一份**。
//
// 背景：CI 的 macOS / Windows 是两个 job。若两边各自上传完整 latest.json，
// 后上传的会覆盖先上传的 —— 结果就是「Mac 能更新，Windows 永远看不到」。
// 因此流程拆成两步：
//   1) 各平台 job：`fragment` 模式，只产出 `{target, url, signature}`；
//   2) 汇总 job：`merge` 模式，把所有片段合成一份完整 manifest。
//
// 下载目录兼容性（第二轮修复）：`actions/download-artifact@v5` 默认把每个
// artifact 解到**同名子目录**，而 `merge-multiple: true` 会把文件平铺。两种
// 形态都要能读，且同一 target 出现两份必须**报错**（不允许重复片段悄悄覆盖）。
//
// 用法：
//   node Scripts/updater-manifest.mjs fragment \
//     --target darwin-aarch64 --artifact path/to/BrewPing.app.tar.gz \
//     --sig path/to/BrewPing.app.tar.gz.sig --tag desktop-v0.2.0 --out fragment.json
//
//   node Scripts/updater-manifest.mjs merge --dir fragments --tag desktop-v0.2.0 \
//     --version 0.2.0 --notes-file notes.md --out latest.json
//
//   node Scripts/updater-manifest.mjs --self-test   # 模拟两种目录结构 + 缺平台
import {
  readFileSync,
  writeFileSync,
  readdirSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
} from "node:fs";
import { basename, join, dirname } from "node:path";
import { tmpdir } from "node:os";
import { createHash } from "node:crypto";

const REPO = "banmu123/BrewPing";
const RELEASE_PREFIX = `https://github.com/${REPO}/releases/download/`;

/** 支持的平台标识必须与真实构建架构一致（Tauri 用 `{os}-{arch}`）。 */
const VALID_TARGETS = new Set([
  "darwin-aarch64",
  "darwin-x86_64",
  "windows-x86_64",
  "windows-aarch64",
  "linux-x86_64",
]);
/** Stable 渠道必须双平台齐全；少一个就不能发布。 */
const REQUIRED_TARGETS = ["darwin-aarch64", "windows-x86_64"];

function arg(name, fallback = undefined) {
  const i = process.argv.indexOf(`--${name}`);
  if (i === -1) return fallback;
  const v = process.argv[i + 1];
  if (v === undefined || v.startsWith("--")) throw new Error(`--${name} 缺少值`);
  return v;
}

function fail(msg) {
  throw new Error(msg);
}

/** 递归收集 *.json（兼容平铺与 artifact 子目录两种结构）。 */
function collectFragments(dir) {
  if (!existsSync(dir)) fail(`片段目录不存在：${dir}`);
  const found = [];
  const walk = (d) => {
    for (const ent of readdirSync(d, { withFileTypes: true })) {
      const p = join(d, ent.name);
      if (ent.isDirectory()) walk(p);
      else if (ent.name.endsWith(".json")) {
        let data;
        try {
          data = JSON.parse(readFileSync(p, "utf8"));
        } catch (e) {
          fail(`片段不是合法 JSON：${p}（${e.message}）`);
        }
        found.push({ path: p, data });
      }
    }
  };
  walk(dir);
  return found;
}

/** 校验签名内容：Tauri 用 minisign 风格，base64 文本且足够长。 */
function validSignature(sig) {
  if (typeof sig !== "string" || sig.length < 100) return false;
  if (!/^[A-Za-z0-9+/=\r\n]+$/.test(sig.trim())) return false;
  try {
    return Buffer.from(sig.trim(), "base64").toString("base64").length > 40;
  } catch {
    return false;
  }
}

/**
 * 汇总的核心纯逻辑（self-test 与真实命令共用）。
 * @returns {{manifest: object, platforms: string[]}}
 */
function buildManifest({ dir, version, notes = "", tag = undefined, required = REQUIRED_TARGETS }) {
  const normalizedVersion = String(version ?? "").replace(/^desktop-/, "").replace(/^v/, "");
  if (!/^\d+\.\d+\.\d+$/.test(normalizedVersion)) {
    fail(`--version 非法：${version}（要求 X.Y.Z）`);
  }
  const entries = collectFragments(dir);
  if (entries.length === 0) fail(`目录里没有任何片段：${dir}`);

  const byTarget = new Map();
  for (const { path, data } of entries) {
    const target = data?.target;
    if (!VALID_TARGETS.has(target)) fail(`${path} 平台标识非法或未知：${target}`);
    if (byTarget.has(target)) {
      fail(`同一平台出现两份片段：${target}\n  - ${byTarget.get(target)}\n  - ${path}`);
    }
    byTarget.set(target, path);

    // URL 必须指向本仓库、本 tag 的正式下载，且文件名与片段里的 artifact 一致
    const url = data.url;
    if (typeof url !== "string" || !url.startsWith(RELEASE_PREFIX)) {
      fail(`${path} 的 URL 不是本仓库 Release 下载：${url}`);
    }
    const urlTag = url.slice(RELEASE_PREFIX.length).split("/")[0];
    if (!/^desktop-v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(urlTag)) {
      fail(`${path} 的 URL tag 非法：${urlTag}`);
    }
    if (tag && urlTag !== tag) {
      fail(`${path} 的 URL 指向 ${urlTag}，但本次发布 tag 是 ${tag}`);
    }
    if (!data.artifact || !url.endsWith(`/${data.artifact}`)) {
      fail(`${path} 的 artifact 名与 URL 不一致：${data.artifact} vs ${url}`);
    }
    if (!validSignature(data.signature)) {
      fail(`${path} 的 signature 为空或不像 Tauri 签名`);
    }
  }

  for (const target of required) {
    if (!byTarget.has(target)) {
      fail(
        `缺少必需平台片段：${target}。当前只有 ${[...byTarget.keys()].join(", ")} —— 不允许发布不完整 Manifest`,
      );
    }
  }

  const platforms = {};
  for (const [target, path] of byTarget) {
    const data = entries.find((e) => e.path === path).data;
    platforms[target] = { signature: data.signature.trim(), url: data.url };
  }
  return {
    manifest: {
      version: normalizedVersion,
      notes: notes || `BrewPing ${normalizedVersion}`,
      pub_date: new Date().toISOString().replace(/\.\d+Z$/, "Z"),
      platforms,
    },
    platforms: [...byTarget.keys()],
  };
}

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
  if (!/^desktop-v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(tag)) {
    fail(`非法 tag：${tag}（要求 desktop-vX.Y.Z）`);
  }
  if (!existsSync(artifact)) fail(`更新包不存在：${artifact}`);
  if (!existsSync(sig)) fail(`签名文件不存在：${sig}（构建时是否设置了 TAURI_SIGNING_PRIVATE_KEY？）`);

  const signature = readFileSync(sig, "utf8").trim();
  if (!signature) fail(`签名文件为空：${sig}`);

  const name = basename(artifact);
  const fragment = {
    target,
    url: `${RELEASE_PREFIX}${tag}/${name}`,
    signature,
    artifact: name,
    sha256: createHash("sha256").update(readFileSync(artifact)).digest("hex"),
    generatedAt: new Date().toISOString(),
  };
  mkdirSync(dirname(out), { recursive: true });
  writeFileSync(out, JSON.stringify(fragment, null, 2));
  console.log(`✓ 片段已生成：${target} → ${out}`);
}

function fakeFragment(target, artifact, tag) {
  return {
    target,
    url: `${RELEASE_PREFIX}${tag}/${artifact}`,
    signature: Buffer.from("untrusted comment: signature from tauri secret key\n" + "a".repeat(160)).toString("base64"),
    artifact,
  };
}

function selfTest() {
  const root = mkdtempSync(join(tmpdir(), "brewping-manifest-test-"));
  const tag = "desktop-v0.2.0";
  const write = (dir, name, data) => {
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, name), JSON.stringify(data));
  };
  try {
    // A：merge-multiple: true 后的平铺目录
    const flat = join(root, "flat");
    write(flat, "darwin.json", fakeFragment("darwin-aarch64", "BrewPing.app.tar.gz", tag));
    write(flat, "windows.json", fakeFragment("windows-x86_64", "BrewPing_0.2.0_x64-setup.exe", tag));
    const a = buildManifest({ dir: flat, version: "0.2.0", tag });
    if (a.platforms.length !== 2) fail("平铺结构应读到两个平台");
    console.log(`✓ 平铺 fragments/{darwin,windows}.json → latest.json（${a.platforms.join(", ")}）`);

    // B：download-artifact 默认的子目录结构
    const nested = join(root, "nested");
    write(join(nested, "updater-fragment-darwin"), "darwin.json", fakeFragment("darwin-aarch64", "BrewPing.app.tar.gz", tag));
    write(join(nested, "updater-fragment-windows"), "windows.json", fakeFragment("windows-x86_64", "BrewPing_0.2.0_x64-setup.exe", tag));
    const b = buildManifest({ dir: nested, version: "0.2.0", tag });
    if (b.platforms.length !== 2) fail("子目录结构也应读到两个平台");
    console.log(`✓ 子目录 fragments/updater-fragment-*/*.json → latest.json（${b.platforms.join(", ")}）`);

    // C：缺 Windows → 必须失败
    const missing = join(root, "missing");
    write(missing, "darwin.json", fakeFragment("darwin-aarch64", "BrewPing.app.tar.gz", tag));
    let rejected = false;
    try { buildManifest({ dir: missing, version: "0.2.0", tag }); }
    catch (e) { rejected = /缺少必需平台片段：windows-x86_64/.test(e.message); }
    if (!rejected) fail("缺少 Windows 片段时必须失败");
    console.log("✓ 缺 Windows 片段 → 拒绝生成 Manifest");

    // D：同一平台两份（平铺 + 子目录都有）→ 必须失败
    const dup = join(root, "dup");
    write(dup, "darwin.json", fakeFragment("darwin-aarch64", "BrewPing.app.tar.gz", tag));
    write(join(dup, "updater-fragment-darwin"), "darwin.json", fakeFragment("darwin-aarch64", "BrewPing.app.tar.gz", tag));
    write(dup, "windows.json", fakeFragment("windows-x86_64", "BrewPing_0.2.0_x64-setup.exe", tag));
    let dupRejected = false;
    try { buildManifest({ dir: dup, version: "0.2.0", tag }); }
    catch (e) { dupRejected = /同一平台出现两份片段/.test(e.message); }
    if (!dupRejected) fail("重复片段必须失败");
    console.log("✓ 同一平台重复片段 → 拒绝生成 Manifest");

    // E：URL 指向别的 tag → 拒绝
    const wrong = join(root, "wrong");
    write(wrong, "darwin.json", fakeFragment("darwin-aarch64", "BrewPing.app.tar.gz", "desktop-v0.1.9"));
    write(wrong, "windows.json", fakeFragment("windows-x86_64", "BrewPing_0.2.0_x64-setup.exe", tag));
    let tagRejected = false;
    try { buildManifest({ dir: wrong, version: "0.2.0", tag }); }
    catch (e) { tagRejected = /URL 指向/.test(e.message); }
    if (!tagRejected) fail("URL 与发布 tag 不一致时必须失败");
    console.log("✓ URL/tag 不一致 → 拒绝生成 Manifest");

    console.log("✓ Manifest 目录结构与校验自测全部通过");
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

function cmdMerge() {
  const dir = arg("dir");
  const version = arg("version");
  const notesFile = arg("notes-file");
  const out = arg("out");
  const tag = arg("tag");
  if (!dir || !version || !out) fail("merge 需要 --dir --version --out（正式发布还应传 --tag）");
  const notes = notesFile && existsSync(notesFile) ? readFileSync(notesFile, "utf8").trim() : "";
  const { manifest, platforms } = buildManifest({ dir, version, notes, tag });
  mkdirSync(dirname(out), { recursive: true });
  writeFileSync(out, JSON.stringify(manifest, null, 2));
  console.log(`✓ manifest 已生成：${out}`);
  console.log(`  平台：${platforms.join(", ")}`);
}

const mode = process.argv[2];
try {
  if (mode === "fragment") cmdFragment();
  else if (mode === "merge") cmdMerge();
  else if (mode === "--self-test") selfTest();
  else fail("用法：updater-manifest.mjs <fragment|merge|--self-test> ...");
} catch (e) {
  console.error(`✗ ${e.message}`);
  process.exit(1);
}
