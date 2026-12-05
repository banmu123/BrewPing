// 发布 tag 解析的**纯逻辑**（无 I/O），供 release 工作流与单元测试共用。
//
// 关键语义：workflow_dispatch 从任意分支启动时，目标 tag 以**输入**为准，
// 绝不是启动 workflow 时选中的 branch/ref —— 否则会把分支代码发到历史 tag。
export function resolveReleaseTag({ input, ref, event }) {
  const raw = event === "workflow_dispatch" ? input : ref;
  if (typeof raw !== "string" || !/^desktop-v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(raw)) {
    throw new Error(
      `非法发布 tag：${JSON.stringify(raw)}（要求 desktop-vX.Y.Z，例如 desktop-v0.2.0）`,
    );
  }
  return { tag: raw, version: raw.slice("desktop-v".length) };
}
