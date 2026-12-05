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
  if (!fileFailed) console.log(`✓ ${file}：run 块无表达式插值`);
}

if (failed) {
  console.error(
    "\n把表达式放进 `env:`，脚本里用环境变量引用；发布工作流会接触签名私钥，不能马虎。",
  );
  process.exit(1);
}
