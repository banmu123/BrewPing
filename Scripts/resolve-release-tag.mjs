#!/usr/bin/env node
// 工作流 guard 调用：从 env 读取外部输入 → 用共享纯逻辑解析 → 写 GITHUB_OUTPUT。
// 不接收命令行参数（避免任何插值），不打印密钥，只输出校验后的 tag/version。
import { resolveReleaseTag } from "./lib/release-tag.mjs";
import { appendFileSync } from "node:fs";

try {
  const { tag, version } = resolveReleaseTag({
    input: process.env.RAW_INPUT,
    ref: process.env.RAW_REF,
    event: process.env.EVENT,
  });
  console.log(`目标 tag: ${tag}（版本 ${version}）`);
  const out = process.env.GITHUB_OUTPUT;
  if (out) {
    appendFileSync(out, `tag=${tag}\nversion=${version}\n`);
  }
} catch (e) {
  console.error(`::error::${e.message}`);
  process.exit(1);
}
