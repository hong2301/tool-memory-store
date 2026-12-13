# pi 适配层

把通用记忆库接进 pi：每轮自动注入相关记忆，并提供 `memory_add` / `memory_search` 工具。

**完全项目级**——扩展、可执行文件、数据库都跟着某个目录走，不装全局、不污染别的项目。

## 目录结构

```
<角色/项目目录>/
├── .pi/
│   ├── extensions/
│   │   └── memory.ts        ← 扩展
│   └── memory/              ← 记忆库（数据 + 可执行文件）
│       ├── memory.exe
│       ├── memory.db
│       └── blobs/
└── （项目文件）
```

三样东西在一起，拷走目录就是完整备份。

## 安装

```bash
cd <角色/项目目录>

# 1. 建目录
mkdir -p .pi/extensions .pi/memory

# 2. 放可执行文件（从仓库的 dist/ 拷）
cp <仓库>/dist/memory.exe .pi/memory/

# 3. 放扩展
cp <仓库>/adapters/pi/memory.ts .pi/extensions/

# 4. 建库并写第一条
.pi/memory/memory.exe --data .pi/memory add "初始化：这是 <角色名> 的记忆库" --tags init

# 5. 在这个目录启动 pi
pi
```

扩展加载时检查 `.pi/memory/memory.db` 是否存在：

- **有** → 每轮检索并注入
- **没有** → 一个 hook 都不注册，零影响

## 可执行文件怎么找

扩展按这个顺序找 `memory`：

```
1. MEMORY_BIN 环境变量
2. <数据目录>/memory.exe        ← 默认走这个，跟着库走
3. PATH 里的 memory
```

所以正常情况不用设任何环境变量。

## 环境变量

| 变量 | 默认 | 说明 |
|---|---|---|
| `MEMORY_BIN` | `<数据目录>/memory.exe` | 可执行文件路径 |
| `MEMORY_HOME` | `<cwd>/.pi/memory` | 数据目录（设了就忽略项目目录） |
| `MEMORY_TOP` | `5` | 每轮注入几条 |
| `MEMORY_DEBUG` | 关 | 设 `1` 打印检索详情 |

## 运行时行为

```
用户输入
  → query（排除本会话已注入的 id）
  → 命中的注入成一条 custom message
  → 同时把这些 id 记进已注入集合

compaction 发生
  → 清空已注入集合（上下文里的记忆没了，允许重新注入）

用户说「记住这个」
  → 模型调 memory_add → 立即入库（不等整理）

会话继续聊
  → 每轮都会尝试注入新的相关记忆，已注入的不重复
```

## 会话结束怎么归档

扩展不做这件事（pi 没给统一的退出 hook）。在会话结束时手动或由外部脚本：

```bash
.pi/memory/memory.exe --data .pi/memory stage <会话文件.jsonl> --source session
```

存进 `episode` 表，等懒触发整理时提炼成记忆。

pi 的会话文件在：

```
~/.pi/agent/sessions/<编码后的 cwd>/<时间戳>_<id>.jsonl
```

## 升级

```bash
# 换可执行文件（每个目录都要换一遍）
cp <仓库>/dist/memory.exe <角色目录>/.pi/memory/
```

扩展只在接口变化时才需要换。

**库会自动迁移**：新版首次运行时按 `schema_version` 逐版本补列（只加列、只回填，
不删数据），跑一次 `memory stats` 就能确认版本号。升级前建议把 `.pi/memory`
整个目录备份一份。

## 权限限制（给别人用的角色必读）

如果这个角色会被别人（微信、陌生人）使用，加两道闸：

**① 启动参数只给只读工具**

```bash
pi --tools read,grep,find,ls,memory_add,memory_search
```

模型**看不到** `bash`/`write`/`edit`，也就不会被诱导去跑命令或改文件。

**② 用 `guard.ts` 限制路径**

pi 的 `read`/`grep`/`find` 本身不限制路径——`read C:/Windows/win.ini` 是合法的。
所以需要一个 `tool_call` 拦截器：

```ts
pi.on("tool_call", async (event) => {
  if (!ALLOWED.has(event.toolName)) return { block: true, reason: "..." };
  // 检查 event.input.path 是否在 process.cwd() 之内
  if (!inside(event.input.path)) return { block: true, reason: "..." };
});
```

完整的实现见 `../roles/cat/guard.ts`（如果用的是那个仓库布局）。

**③ 记忆不做隔离**

`memory_search` 会把这个库里所有相关内容返回给模型。
如果记忆里有私密信息，任何跟这个角色聊天的人都能问出来。

要隔离的话，两种做法：

- 记忆表加 `visibility` 字段，`private` 只在特定渠道返回
- 或者给外部使用者单独开一个实例（独立目录 + 独立库）

## 已知限制

| 限制 | 说明 |
|---|---|
| 注入会重复 | 只做了会话级去重，跨会话重复避免不了（算不上问题） |
| 每轮一次进程启动 | 约 5~10 ms，对对话无感 |
| 向量全量扫描 | 每次 query 把全部向量读进内存算余弦，几百条无感，上万条会慢 |
