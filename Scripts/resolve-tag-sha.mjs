#!/usr/bin/env node
// 从 env 读取 `git ls-remote --tags` 的输出，输出 `sha=<commit>` 到 GITHUB_OUTPUT。
// 不接收命令行参数；tag 已被上游 resolve-release-tag.mjs 严格校验。
import { resolveTagSha } from "./lib/release-tag.mjs";
import { appendFileSync } from "node:fs";

try {
  const sha = resolveTagSha(process.env.TAG_REFS, process.env.TAG);
  console.log(`目标 ${process.env.TAG} 的 commit SHA: ${sha}`);
  if (process.env.GITHUB_OUTPUT) {
    appendFileSync(process.env.GITHUB_OUTPUT, `sha=${sha}\n`);
  }
} catch (e) {
  console.error(`::error::${e.message}`);
  process.exit(1);
}
