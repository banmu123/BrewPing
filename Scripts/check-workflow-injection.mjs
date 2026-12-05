#!/usr/bin/env node
// 工作流注入静态检查：`run:` 脚本块里**不允许**出现 `${{ … }}`。
//
// 原因：`${{ github.event.inputs.tag }}` 这类表达式是**文本插值** ——
// 值里带 `$(…)` / 反引号 / 换行就会直接变成 shell 代码。发布工作流能碰到
// 更新签名私钥、Apple 证书与公证凭据，因此一律改成：
//
//   env:
//     TAG: ${{ needs.guard.outputs.tag }}
//   run: |
//     echo "$TAG"      # 变量展开，不参与解析
//
// `env:` / `with:` / `if:` / `ref:` 属于数据位，仍可使用表达式（本脚本不检查）。
//
// 用法：node Scripts/check-workflow-injection.mjs [files…]
import { readFileSync, readdirSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const dir = join(root, ".github", "workflows");

const files = process.argv.slice(2).length
  ? process.argv.slice(2)
  : readdirSync(dir)
      .filter((f) => f.endsWith(".yml") || f.endsWith(".yaml"))
      .map((f) => join(dir, f));

/** 找出所有 `run:` 块的正文行（支持 `run: |`、`run: >`、单行 `run: cmd`）。 */
function runBlocks(text) {
  const lines = text.split("\n");
  const blocks = [];
  for (let i = 0; i < lines.length; i++) {
    const m = lines[i].match(/^(\s*)(?:-\s+)?run:\s*(.*)$/);
    if (!m) continue;
    const indent = m[1].length;
    const inline = m[2];
    if (inline && !/^[|>]/.test(inline)) {
      blocks.push({ line: i + 1, text: inline });
      continue;
    }
    // 块标量：吃到缩进回退为止
    let j = i + 1;
    const body = [];
    while (j < lines.length) {
      const line = lines[j];
      if (line.trim() === "") {
        body.push("");
        j++;
        continue;
      }
      const leading = line.length - line.trimStart().length;
      if (leading <= indent) break;
      body.push(line);
      j++;
    }
    blocks.push({ line: i + 1, text: body.join("\n") });
    i = j - 1;
  }
  return blocks;
}

/**
 * 第二类错误：**job 级 `env:` 里用了该层不可用的上下文**。
 *
 * `runner` / `secrets` / `steps` / `job` 只在 step 里可用；写进 job 级 env，
 * GitHub 会报 `Invalid workflow file … Unrecognized named-value` —— 而且整个
 * workflow **一行都不跑**（jobs = 0），排查成本极高（本次真踩过）。
 */
function jobLevelEnvViolations(text) {
  const lines = text.split("\n");
  const out = [];
  let inJobs = false;
  let inJob = false;
  let inJobEnv = false;
  const bad = /\$\{\{\s*(runner|secrets|steps|job)\./;
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (/^jobs:\s*$/.test(line)) { inJobs = true; continue; }
    if (!inJobs) continue;
    if (/^[a-zA-Z_]/.test(line)) { inJob = false; inJobEnv = false; continue; } // 离开 jobs
    if (/^  [A-Za-z0-9_-]+:\s*$/.test(line)) { inJob = true; inJobEnv = false; continue; }
    if (!inJob) continue;
    if (/^    env:\s*$/.test(line)) { inJobEnv = true; continue; }
    if (inJobEnv) {
      const indent = line.length - line.trimStart().length;
      if (line.trim() === "" || line.trim().startsWith("#")) continue;
      if (indent <= 4) { inJobEnv = false; continue; }
      if (bad.test(line)) out.push({ line: i + 1, text: line.trim() });
    }
  }
  return out;
}

let failed = false;
for (const file of files) {
  const text = readFileSync(file, "utf8");
  let fileFailed = false;
  for (const block of runBlocks(text)) {
    if (!block.text.includes("${{")) continue;
    fileFailed = true;
    failed = true;
    const expanded = block.text
      .split("\n")
      .map((l, idx) => ({ l, idx }))
      .filter(({ l }) => l.includes("${{"));
    for (const { l, idx } of expanded) {
      console.error(
        `${file}:${block.line + idx}: run 脚本里出现表达式插值（存在命令注入风险）：${l.trim()}`,
      );
    }
  }
  const ctxViolations = jobLevelEnvViolations(text);
  for (const v of ctxViolations) {
    failed = true;
    fileFailed = true;
    console.error(
      `${file}:${v.line}: job 级 env 用了该层不可用的上下文（整个 workflow 会判 Invalid）：${v.text}`,
    );
  }
  if (!fileFailed) console.log(`✓ ${file}：run 块无表达式插值，job 级 env 无非法上下文`);
}

if (failed) {
  console.error(
    "\n把表达式放进 `env:`，脚本里用环境变量引用；发布工作流会接触签名私钥，不能马虎。",
  );
  process.exit(1);
}
