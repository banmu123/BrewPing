import test from "node:test";
import assert from "node:assert/strict";
import { resolveReleaseTag } from "../lib/release-tag.mjs";

test("push tag 事件：目标 tag 来自 github.ref_name", () => {
  assert.deepEqual(resolveReleaseTag({ event: "push", ref: "desktop-v0.2.0", input: "" }), {
    tag: "desktop-v0.2.0",
    version: "0.2.0",
  });
});

test("★ workflow_dispatch 从 main 分支启动、输入较早的合法 tag：以输入为准", () => {
  // 这正是审核要求覆盖的场景：启动者选中的 ref 是 main，但输入 desktop-v0.1.0。
  // 解析结果必须是 0.1.0，绝不能是 main。
  assert.deepEqual(
    resolveReleaseTag({ event: "workflow_dispatch", ref: "main", input: "desktop-v0.1.0" }),
    { tag: "desktop-v0.1.0", version: "0.1.0" },
  );
});

test("workflow_dispatch 从 feature 分支启动、输入 tag：同样以输入为准", () => {
  assert.deepEqual(
    resolveReleaseTag({
      event: "workflow_dispatch",
      ref: "fix/tauri-release-win-socket",
      input: "desktop-v0.3.1",
    }),
    { tag: "desktop-v0.3.1", version: "0.3.1" },
  );
});

test("空输入 / 空 ref 被拒绝", () => {
  for (const args of [
    { event: "workflow_dispatch", input: "", ref: "main" },
    { event: "push", ref: "", input: "" },
  ]) {
    assert.throws(() => resolveReleaseTag(args), /非法发布 tag/);
  }
});

test("旧 SwiftUI tag 与非预期格式被拒绝（渠道隔离）", () => {
  for (const bad of [
    "v1.0.0",
    "desktop-v1.0",
    "desktop-v1.0.0-rc1",
    "desktop-v1.0.0\nrm -rf /",
    "desktop-v1.0.0;echo hi",
    "release-v1.0.0",
    "desktop-v01.2.3",
  ]) {
    assert.throws(
      () => resolveReleaseTag({ event: "workflow_dispatch", input: bad, ref: "main" }),
      /非法发布 tag/,
      `应拒绝 ${JSON.stringify(bad)}`,
    );
  }
});

test("版本号从 tag 正确剥离", () => {
  assert.equal(
    resolveReleaseTag({ event: "workflow_dispatch", input: "desktop-v10.20.30", ref: "x" }).version,
    "10.20.30",
  );
});
