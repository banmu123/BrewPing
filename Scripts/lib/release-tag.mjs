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

/**
 * 从 `git ls-remote --tags` 的输出里挑出目标 tag 的**commit SHA**。
 *
 * - annotated tag：同时有 `refs/tags/<tag>`（tag 对象）和 `refs/tags/<tag>^{}`
 *   （peeled commit）→ 必须用 peeled；
 * - lightweight tag：只有直接 ref → 用直接 SHA；
 * - 目标不存在 / 输出为空 / 混入别的 tag / 同一 ref 冲突 → 一律报错，
 *   **绝不**回退到分支 HEAD 或别的 tag 的 SHA。
 */
export function resolveTagSha(lsRemoteOutput, tag) {
  if (typeof tag !== "string" || !/^desktop-v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(tag)) {
    throw new Error(`非法 tag：${JSON.stringify(tag)}`);
  }
  const directRef = `refs/tags/${tag}`;
  const peeledRef = `${directRef}^{}`;
  const seen = new Map();
  for (const line of String(lsRemoteOutput ?? "").split("\n")) {
    const m = line.trim().match(/^([0-9a-fA-F]{40})\s+(refs\/tags\/\S+)$/);
    if (!m) continue;
    const [, sha, ref] = m;
    if (ref !== directRef && ref !== peeledRef) continue; // 不是目标 tag，忽略
    if (seen.has(ref) && seen.get(ref) !== sha) {
      throw new Error(`tag ${tag} 的 ${ref} 返回了多个不同 SHA，拒绝随机选取`);
    }
    seen.set(ref, sha.toLowerCase());
  }
  if (seen.size === 0) throw new Error(`远程不存在 tag ${tag}（ls-remote 无匹配 ref）`);
  const peeled = seen.get(peeledRef);
  if (peeled) {
    if (!/^[0-9a-f]{40}$/.test(peeled)) throw new Error(`peeled SHA 格式非法：${peeled}`);
    return peeled; // annotated：优先 peeled commit
  }
  const direct = seen.get(directRef);
  if (!direct || !/^[0-9a-f]{40}$/.test(direct)) {
    throw new Error(`tag ${tag} 的 commit SHA 缺失或格式非法`);
  }
  return direct; // lightweight
}
