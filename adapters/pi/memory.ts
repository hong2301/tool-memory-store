/**
 * pi 适配层：把「通用记忆库」接进 pi。
 *
 * 只做四件事：
 *   1. 每轮用用户输入检索记忆，注入成一条 custom message
 *   2. 会话内去重：已注入的 id 用 --exclude 排掉
 *   3. compaction 之后清空去重集合（上下文丢了，记忆得重新注入）
 *   4. 注册 memory_add / memory_search 工具，让模型主动读写
 *
 * 启用条件（opt-in，零打扰）：
 *   当前 cwd 下存在 `.pi/memory/memory.db`，或者设了 MEMORY_HOME。
 *   没有库 → 一个 hook 都不注册，不影响任何行为。
 *
 * 环境变量：
 *   MEMORY_BIN     memory 可执行文件路径（默认找 <数据目录>/memory.exe，再退回 PATH）
 *   MEMORY_HOME    数据目录（默认 <cwd>/.pi/memory）
 *   MEMORY_TOP     每轮注入几条（默认 5）
 *   MEMORY_DEBUG=1 打印检索详情
 */

import { execFileSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";

const DEBUG = process.env.MEMORY_DEBUG === "1";
let LOG_FILE = "";

function trace(msg: string) {
  if (!LOG_FILE) return;
  try {
    require("node:fs").appendFileSync(
      LOG_FILE,
      `[${new Date().toISOString()}] ${msg}
`,
    );
  } catch { /* ignore */ }
}
/** 注入分组：灵魂条目最多几条、聊天记忆最多几条 */
const SOUL_LIMIT = 3;
const RECENT_LIMIT = 2;

const TOP = Number(process.env.MEMORY_TOP ?? 5) || 5;
const DATA_SUBDIR = path.join(".pi", "memory");

const EXE_NAME = process.platform === "win32" ? "memory.exe" : "memory";

/**
 * 找 memory 可执行文件。优先级：
 *   1. MEMORY_BIN 环境变量
 *   2. <数据目录>/memory.exe     ← 跟着记忆库走，项目自包含
 *   3. PATH 里的 memory
 */
function binPath(dataDir: string): string {
  if (process.env.MEMORY_BIN) return process.env.MEMORY_BIN;
  const local = path.join(dataDir, EXE_NAME);
  if (fs.existsSync(local)) return local;
  return EXE_NAME;
}

/** 找数据目录。只有 db 已存在才算启用（避免自动建库把每个目录都污染）。 */
function resolveDataDir(cwd: string): string | null {
  const env = process.env.MEMORY_HOME;
  if (env && env.trim()) {
    const dir = path.resolve(env.trim());
    return fs.existsSync(path.join(dir, "memory.db")) ? dir : null;
  }
  const dir = path.join(cwd, DATA_SUBDIR);
  return fs.existsSync(path.join(dir, "memory.db")) ? dir : null;
}

function run(args: string[], dataDir: string, input?: string): string {
  const out = execFileSync(binPath(dataDir), ["--data", dataDir, ...args], {
    encoding: "utf8",
    timeout: 10_000,
    windowsHide: true,
    input,
  });
  return out;
}

/** 从 --plain 输出里抽出被注入的记忆 id（形如 `[#12 3.4分 tag] ...`） */
function extractIds(plain: string): number[] {
  const ids: number[] = [];
  for (const m of plain.matchAll(/#(\d+)/g)) {
    const id = Number(m[1]);
    if (Number.isFinite(id)) ids.push(id);
  }
  return [...new Set(ids)];
}

export default function memoryExtension(pi: any) {
  const cwd = process.cwd();
  const dataDir = resolveDataDir(cwd);
  if (!dataDir) {
    if (DEBUG) console.error(`[memory] 未启用（${cwd} 下没有 ${DATA_SUBDIR}/memory.db）`);
    return;
  }

  LOG_FILE = path.join(dataDir, "extension.log");
  trace(`扩展启用 dataDir=${dataDir} bin=${binPath(dataDir)}`);

  /** 本会话已经注入过的记忆 id */
  const injected = new Set<number>();

  /**
   * 每轮把用户说的话存进 episode（不调模型，一次 INSERT 约 1ms）。
   * 这样对话内容会攒着，等懒触发整理时提炼成记忆——
   * 否则只有模型主动 memory_add 的内容能进库，其余全丢。
   */
  function stageTurn(prompt: string) {
    // 去掉 agent_send 带来的包装，只留正文
    let text = prompt.trim();
    text = text.replace(/^\[agent-network\][\s\S]*?\n/, "");
    text = text.replace(/\n*\(If a reply is expected[\s\S]*$/, "");
    // 剩下是 JSON 的话，把各个 value 拼起来
    if (text.startsWith("{") && text.endsWith("}")) {
      try {
        const obj = JSON.parse(text);
        const parts = Object.values(obj).filter((v) => typeof v === "string") as string[];
        if (parts.length) text = parts.join("\n");
      } catch { /* 不是合法 JSON 就原样保留 */ }
    }
    text = text.trim();
    if (text.length < 6) return; // 太短的不值得存（"嗯""好"）
    try {
      run(["stage", "-", "--source", "turn"], dataDir, text);
    } catch (e) {
      trace(`  stage 失败：${String(e)}`);
    }
  }

  pi.on("before_agent_start", async (event: any) => {
    // 用户打字是 "user"；agent_send / pi.sendMessage 进来的是 "custom"，两者都要处理
    let prompt = "";
    if (event?.messageType === "user") {
      prompt = String(event?.prompt ?? "");
    } else if (event?.messageType === "custom") {
      const c = event?.message?.content;
      prompt = typeof c === "string" ? c : Array.isArray(c)
        ? c.map((x: any) => (typeof x === "string" ? x : x?.text ?? "")).join(" ")
        : "";
    } else {
      trace(`跳过：未知 messageType=${event?.messageType}`);
      return;
    }
    trace(`before_agent_start messageType=${event?.messageType} promptLen=${prompt.length}`);
    if (prompt.trim().length < 2) {
      trace("  跳过：prompt 太短");
      return;
    }

    // 用 JSON 输出（需要 id 做去重），注入时只保留 content
    const args = ["query", prompt, "--top", String(TOP)];
    if (injected.size > 0) {
      args.push("--exclude", [...injected].join(","));
    }

    let raw = "";
    try {
      raw = run(args, dataDir);
    } catch (e) {
      trace(`  检索失败：${String(e)}`);
      return;
    }

    let rows: any[] = [];
    try {
      rows = JSON.parse(raw);
    } catch {
      trace("  检索结果不是 JSON，跳过");
      return;
    }
    if (!Array.isArray(rows) || rows.length === 0) {
      trace("  跳过：没有命中");
      stageTurn(prompt);
      return;
    }

    const ids = rows.map((r) => Number(r.id)).filter((n) => Number.isFinite(n));
    for (const id of ids) injected.add(id);
    trace(`  注入 ids=${JSON.stringify(ids)} 累计=${injected.size}`);

    stageTurn(prompt);

    // 分组注入：灵魂条目再多，也要给「最近的事」留位置。
    //
    // 不这么做的话，日记整理出的一百多条 importance 5 会把 top 5
    // 全占满，聊天记忆永远进不来 —— 那它就只记得「我是谁」，
    // 不记得「昨天谁找过我」。
    const soul = rows.filter((r) => r?.source === "diary" || r?.source === "manual").slice(0, SOUL_LIMIT);
    const recent = rows.filter((r) => r?.source === "chat").slice(0, RECENT_LIMIT);

    const parts: string[] = [];
    if (soul.length > 0) {
      parts.push("### 我自己的事\n" + soul.map((r) => `- ${String(r.content ?? "").trim()}`).join("\n"));
    }
    if (recent.length > 0) {
      parts.push("### 最近\n" + recent.map((r) => `- ${String(r.content ?? "").trim()}`).join("\n"));
    }
    // 兜底：分组后一条都没有（老数据没标 source）就退化回平铺
    const body =
      parts.length > 0
        ? parts.join("\n\n")
        : rows.map((r) => `- ${String(r.content ?? "").trim()}`).join("\n");

    return {
      message: {
        customType: "memory-context",
        content: "## 记忆\n\n" + body,
        display: true,
      },
    };
  });

  // compaction 之后上下文里的记忆没了，允许重新注入
  pi.on("session_compact", async () => {
    injected.clear();
    if (DEBUG) console.error("[memory] compaction 后清空去重集合");
  });

  pi.registerTool({
    name: "memory_add",
    label: "记住",
    description:
      "把值得长期保留的事实、决定、偏好写进本地记忆库。用户说『记住这个』『记下来』时调用。content 写完整句子（不要只写关键词）。",
    parameters: {
      type: "object",
      properties: {
        content: { type: "string", description: "要记住的内容，一句完整的话" },
        tags: { type: "string", description: "标签，逗号分隔，可省略" },
        importance: {
          type: "number",
          description: "重要度 1-5，默认 3。方向性决定/血泪教训用 4-5",
        },
      },
      required: ["content"],
    },
    async execute(_id: string, params: any) {
      const content = String(params?.content ?? "").trim();
      if (!content) {
        return { content: [{ type: "text", text: "content 不能为空" }], details: {} };
      }
      const args = ["add", content];
      if (params?.tags) args.push("--tags", String(params.tags));
      if (params?.importance) args.push("--importance", String(params.importance));
      try {
        const out = run(args, dataDir);
        return { content: [{ type: "text", text: `已记住：${content}` }], details: { out } };
      } catch (e) {
        return { content: [{ type: "text", text: `写入失败：${String(e)}` }], details: {} };
      }
    },
  });

  pi.registerTool({
    name: "memory_search",
    label: "查记忆",
    description:
      "在本地记忆库里按关键词搜索。每轮会自动注入相关记忆，这个工具用于需要看更多细节、或确认某件事是否记过时手动查。",
    parameters: {
      type: "object",
      properties: {
        query: { type: "string", description: "关键词或一句话" },
        limit: { type: "number", description: "返回几条，默认 10" },
      },
      required: ["query"],
    },
    async execute(_id: string, params: any) {
      const q = String(params?.query ?? "").trim();
      if (!q) {
        return { content: [{ type: "text", text: "query 不能为空" }], details: {} };
      }
      const limit = Math.max(1, Math.min(50, Number(params?.limit ?? 10) || 10));
      try {
        const out = run(["query", q, "--top", String(limit), "--plain"], dataDir);
        // 手动查到的也算已注入，避免下一轮自动注入重复
    const injectedNow = extractIds(out);
    for (const id of injectedNow) injected.add(id);
    trace(`  注入 ids=${JSON.stringify(injectedNow)} 累计=${injected.size}`);
        return {
          content: [{ type: "text", text: out.trim() || `没找到和「${q}」相关的记忆` }],
          details: {},
        };
      } catch (e) {
        return { content: [{ type: "text", text: `检索失败：${String(e)}` }], details: {} };
      }
    },
  });

  pi.registerTool({
    name: "memory_history",
    label: "翻旧账",
    description:
      "看一条记忆的版本链：它取代了谁、又被谁取代。想确认「我以前是怎么想的」，或者想不通某条记忆为什么变了，用它。id 从 memory_search 结果里的 #12 里取。",
    parameters: {
      type: "object",
      properties: {
        id: { type: "number", description: "记忆 id" },
      },
      required: ["id"],
    },
    async execute(_id: string, params: any) {
      const mid = Number(params?.id);
      if (!Number.isFinite(mid)) {
        return { content: [{ type: "text", text: "id 得是个数字" }], details: {} };
      }
      try {
        const out = run(["history", String(mid)], dataDir);
        return { content: [{ type: "text", text: out.trim() }], details: {} };
      } catch (e) {
        return { content: [{ type: "text", text: `翻不到：${String(e)}` }], details: {} };
      }
    },
  });

  if (DEBUG) console.error(`[memory] 已启用，数据目录：${dataDir}`);
}
