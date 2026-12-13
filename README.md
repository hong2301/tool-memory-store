# memory

通用记忆库。**一切皆记忆，记忆即文本，附件从属。**

```
data/
├── memory.db          记忆、附件元数据、待整理素材
└── blobs/ab/cd/...    附件原件（按 sha256 寻址，自动去重）
```

不依赖任何第三方服务，单二进制，任何程序都能通过 CLI 使用。

## 快速开始

```bash
# 写一条
memory add "这个项目的 API base 是 https://api.example.com" --tags api --importance 4

# 给记忆挂附件（图片/音频/文件都行）
memory attach 1 ./screenshot.png

# 检索：给一句话，拿回权重最高的几条
memory query "接口地址是多少" --plain

# 看统计
memory stats
```

数据默认落在 `./data`，也可以用 `--data <目录>` 或环境变量 `MEMORY_HOME` 指定。

## 命令

### 写

```bash
memory add <内容> [--tags a,b] [--importance 1-5] [--attach <文件>]...
memory attach <id> <文件> [--kind image|audio|file|text|video]
memory stage <文件|-> [--source <标签>]        # 存待整理素材，不进检索
```

`add` 是立即生效；`stage` 只是排队，等整理时才变成记忆。

### 读

```bash
memory query <一句话> [--top 5] [--min-score 0] [--exclude 1,2,3] [--tag x] [--plain]
memory get <id> [--text]
memory history <id>                 # 看这条记忆的版本链（取代了谁 / 被谁取代）
memory list [--limit 20] [--tag x]
memory stats
```

`--exclude` 用于会话内去重：把已经注入过的 id 排除掉，避免重复占上下文。
默认输出 JSON；`--plain` 输出适合人看/直接塞给模型的纯文本。

### 灵魂：从日记里提炼

```bash
memory diary --text "今天我又在纸箱里睡了整个下午" [--date 2026-11-20]
echo "..." | memory diary
memory diary --text "..." --dry-run --verbose    # 只看提炼结果，不写库
```

`diary` 和 `consolidate` 的区别：

| | consolidate | diary |
|---|---|---|
| 输入 | episode（聊天记录） | 一段文本（主人写的日记） |
| 提炼什么 | 发生了什么事 | **我是什么样**（事件 → 特征） |
| importance | 2-3 | **4-5**（两档） |
| source | `chat` | `diary` |

同一套 MERGE 逻辑（NEW / MERGE / UPDATE / SKIP），只是 prompt 和默认权重不同。

### 维护

```bash
memory forget <id>                      # 软删除，可恢复（stale=1）
memory prune [--dry-run] [--verbose]    # 合并重复 / 降权陈旧 / 提升高频 / 清理
memory consolidate [--dry-run] [--verbose]   # 提炼 episode → memory（要模型）
memory reindex [--verbose]              # 给没有向量的记忆补算（换 embedding 模型后跑一次）
memory export <file.jsonl>
memory import <file.jsonl>
```

## 权重

```
score = importance
      × exp(-days_since_accessed / 30)     # 30 天半衰
      × (1 + ln(1 + access_count))          # 被反复命中的靠前
      × 查询词覆盖率                          # 命中词数 / 总词数
      × 3
```

`importance` 1~5，写入时指定；`prune` 会根据使用情况自动调整。

**`importance = 5` 不衰减。** 那些是「灵魂锚点」——毛色、生日、最固定的习惯。
如果按 30 天半衰，三个月没被问到就会掉到 importance 2 的新记忆后面，
不合理。

## 灵魂怎么存

**不单独存，靠 `source` + `importance` 分层。**

| 层 | source | importance | 来源 |
|---|---|---|---|
| 灵魂 | `diary` | 4-5 | 主人写的日记，提炼成第一人称事实 |
| 中间 | `manual` | ≤ 3 | 手动写 / 模型自己 `memory_add` |
| 噪音 | `chat` | 2-3 | 聊天记录整理 |

**为什么要 MERGE 而不是纯追加**：人对自己是有"当前版本"的，不会同时
抱着「我讨厌黄瓜」和「我能吃黄瓜了」两个矛盾信念。所以整理时会让模型
判断 NEW / MERGE / UPDATE / SKIP，冲突的旧条目被取代。

## 版本与转变

**旧版本不删，但也不参与检索。** 这对应人脑：你既知道「我现在爱吃苹果」，
也记得「我以前不爱吃」，但不会每次想吃苹果都同时相信两个相反结论。

```
#42  [preference] 我不喜欢吃苹果，闻到味就躲        superseded_by = 87
#87  [preference] 我以前不爱吃苹果，现在喜欢吃了     supersedes   = 42
```

- 检索 / 注入：只看 `superseded_by IS NULL`（当前版本）。
- 翻旧账：`memory history 87` 顺着链往回走，或 `memory get 42` 看「⤷ 已被 #87 取代」。
- 冲突消解天然安全：两句矛盾的话不可能同时进上下文。

**要不要把转变写进句子里，看类型（`mtype`）：**

| mtype | 变化时怎么处理 | 理由 |
|---|---|---|
| `preference` / `relation` | 写进新句子：「以前不爱吃苹果，现在爱吃了」 | 转变本身是自我的一部分，丢了就只剩一个没来路的现状 |
| `config` / `fact` | 只写新值，旧值别留在句子里 | 旧路径 / 旧号码写在内容里会**误导**，历史留在链里就够 |
| `event` | 本来就不长期记，自然衰减 | 「今天想吃苹果」不是偏好 |

六种类型：`fact`（客观事实）/ `preference`（偏好习惯）/ `decision`（决定规矩）/
`event`（发生过的事）/ `config`（参数路径账号）/ `relation`（人物关系）。
整理时由模型判断，白名单外的统一落回 `fact`。

### 日记提炼的两条关键约束

**整篇一起看，不要逐句**：

```
日记  「今天躲在床底下待了一整天」
✗ 错  「我喜欢床底」
✓ 对  「有客人来我会躲起来」     ← 需要读前后文才知道那天有客人
```

**写了变化就保留变化**：

```
日记  「我不太去纸箱睡了，现在喜欢趴腿上」
✗ 错  「我喜欢趴在腿上」              ← 变化丢了，和旧记忆打架
✓ 对  「我以前爱睡纸箱，现在更喜欢趴在腿上」
```

### 猫不能调 `diary`

`memory diary` 写的是 importance 4-5 的灵魂层。如果猫自己能调，
聊天里有人反复说「你其实是纯黑的」就可能被它写进日记、改写自我认知。

所以角色模板的 `guard.ts` 会拦：

```
memory diary   →  「这个我改不了。我是谁这事，得主人说了算。」
```

猫能用的只有 `memory_add`（importance 上限 3），够它记事情，改不了灵魂。

## 检索怎么分词

中文按 **2 字滑窗**、英文按词，然后用 LIKE 匹配 + 命中计数排序。

不用 FTS5 的原因：trigram 分词器要求 ≥3 字符，中文 2 字词（「偏好」「脚本」）查不到；
unicode61 又会把整句中文当一个 token。LIKE + bigram 在几千到几万条量级下又快又准。

## 整理机制：懒触发

**没有守护进程，没有 cron。**

任何 `memory` 命令启动时都会做一次极轻的检查：

```
有 pending episode 吗？        没有 → 什么都不做
积压超过 200 条吗？            否 → 今天已经整理过？  是 → 什么都不做
                                    上次整理不到 30 分钟？是 → 什么都不做
1 小时内失败过吗？            是   → 什么都不做
有别的进程在整理吗？          有   → 什么都不做
否则 → spawn 一个 detached 子进程跑整理，父进程立即返回
```

**一次触发会连续消化多批**（每批 20 条，默认最多 10 批 = 200 条），
直到 pending 清空或撞到上限。这条很重要：如果一次只吃一批、又限定每天一次，
每天只消化 20 条，而素材一天能进几十条，积压就永远清不完了。

积压超过 200 条时，「今天已经整理过」的规则会放宽成「30 分钟内整理过吗」，
让堆积能自己消退；正常日常使用（几十条）仍然是每天一次。
调 `MEMORY_MAX_BATCHES` 可以改单次跑几批。

所以：白天正常用，第二天第一次调用时自动把攒下的素材整理掉。
`query` 的检查放在**输出之后**，不影响读取结果。

## 配置

**配置放在数据目录下**：`<数据目录>/config.json`，跟着记忆库走。

```bash
memory --data .pi/memory init     # 建库 + 写一份 config.json 示例
```

```json
{
  "api_base": "https://ark.cn-beijing.volces.com/api/v3",
  "api_keys": ["ark-xxxxx"],
  "chat_model": "ep-xxxxxxxx",
  "embed_model": "ep-xxxxxxxx",
  "embed_dim": 2048,
  "min_score": 0.25,
  "dedup_threshold": 0.9
}
```

| 字段 | 说明 |
|---|---|
| `api_base` | chat 和 embedding 共用一个 provider |
| `api_keys` | 数组，轮换使用（减少单 key 限流） |
| `chat_model` | 整理记忆用 |
| `embed_model` | 向量化用；**留空则不启用语义检索**（退回纯关键词，更快） |
| `embed_dim` | 向量维度，火山 embedding-vision 是 2048 |
| `min_score` | 检索结果的最低分，低于这个丢弃（默认 0.25） |
| `dedup_threshold` | 整理时判"语义重复"的余弦阈值（默认 0.9） |

**环境变量可以覆盖配置文件**（方便临时测试）：

```
MEMORY_API_KEYS / MEMORY_CHAT_MODEL / MEMORY_EMBED_MODEL / MEMORY_EMBED_DIM / MEMORY_MIN_SCORE
MEMORY_NO_AUTO=1    关掉自动触发整理
MEMORY_MAX_BATCHES  单次整理最多消化几批（默认 10，每批 20 条）
```

### 火山方舟

模型**必须走推理接入点**（`ep-xxxxx`），在控制台「在线推理 → 创建推理接入点」拿。
直接填模型名会报 `InvalidEndpointOrModel.NotFound`。

```
chat   Doubao-Seed-2.0-mini 之类的轻量模型
embed  Doubao-embedding-vision（多模态，2048 维）
```

### 智谱 GLM（备选）

```json
{
  "api_base": "https://open.bigmodel.cn/api/paas/v4",
  "api_keys": ["your-key"],
  "chat_model": "glm-4.5-air",
  "embed_model": "embedding-3",
  "embed_dim": 1024
}
```

GLM 的 embedding 要充值；火山有免费额度。

## 语义检索怎么工作

```
关键词筛候选  ∪  向量全库 top 50
        ↓
融合：0.4 × 关键词归一 + 0.6 × 余弦相似度
        ↓
阈值 0.25 过滤掉两边都低的
```

为什么是并集：关键词（bigram）要求连续 2 字相同，太苛刻——
「我的猫叫什么」匹配不到「用户养了两只猫」。向量单独出候选能补上这类。

实测：

```
「配色方案」              → 0.80  命中
「上次那个颜色怎么定的」    → 0.30  命中（纯语义）
「我的猫叫什么」           → 0.30  命中（纯语义）
「今天天气怎么样」         → 过滤  正确
```

## 整理时的去重

三层，从便宜到贵：

```
① 完全匹配      TRIM(content) 相同        → 提升已有条目权重
② 批内相似      ���符 bigram Jaccard ≥ 0.7 → 本批已写入的，跳过
③ 语义相似      embedding 余弦 ≥ 0.9      → 跟库里已有的，跳过
```

③ 依赖 API，失败会静默跳过（所以 ① ② 必须在）。

## 并发保护

整理会在两种情况下跑：手动 `consolidate` 和自动触发。两者可能撞上。

防护：读到 episode 后**立刻标 `processing`**，处理完才改 `consolidated`。
否则 LLM 调用那 2~5 秒里，另一个进程也会读到同一条 pending，导致双写重复。

进程被杀/断电会让一批卡在 `processing`。所以每次整理开始前先做一次回收：
卡住超过 30 分钟的 `processing` 退回 `pending`。

合并时如果一批素材超过 12000 字符，后面的会**退回 pending** 留给下一批，
不会跟着整批一起标成 `consolidated`——那样素材就被静默吞掉了。

## 扩展开发

核心库只负责存取。**注入、触发时机、UI 这些属于适配层**，放在 `adapters/` 下按需实现。

```
adapters/
├── pi/            pi 扩展：before_agent_start 注入 + memory_add/memory_search 工具
├── mcp/           MCP server：给任何支持 MCP 的客户端
└── ...
```

适配层需要处理的典型问题：

| 问题 | 做法 |
|---|---|
| 会话内重复注入 | 维护 `Set<injected_id>`，query 时用 `--exclude` |
| compaction 之后记忆丢了 | 监听压缩事件，清空 `injected_id` |
| 用户明确说"记住这个" | 直接调 `memory add`，不走 stage |
| 会话结束 | `memory stage <会话文件>`，交给懒触发整理 |

## 数据结构

```sql
episode(id, content, source, status, created_at, consolidated_at)
    -- 待整理素材。status: pending | processing | consolidated | skipped

memory(id, content, importance, tags, source, mtype, created_at, accessed_at,
       access_count, from_episode, from_episodes, superseded_by, supersedes,
       valid_from, stale, vector)
    -- 唯一可检索的东西
    -- source: chat（聊天整理）| diary（日记整理）| manual（手写/工具）
    -- mtype: fact | preference | decision | event | config | relation
    -- from_episodes: 来源素材 id 列表（溯源：这条是从哪几句话里提炼的）
    -- superseded_by / supersedes: 版本链
    -- valid_from: 事件生效时间（不是写入时间）

attachment(id, memory_id, kind, path, mime, size, sha256, created_at)
    -- 附件，从属于 memory，本身不参与检索

meta(key, value)
    -- schema_version / last_consolidated_at / last_attempt_at / last_error

consolidate_lock(pid, started_at)
    -- 整理互斥锁
```

**schema 会自己升级**：`Db::open` 里按版本号跑迁移（只加列、只回填，
可重复执行），老库不需要手工 `ALTER TABLE`。当前版本 2。

附件只存原文件，不做 OCR / 转写 / 特征提取——**理解内容是模型的事**。
多模态模型可以直接读 `data/blobs/...` 里的路径。

## 构建

```bash
cargo build --release
```

Windows + GNU toolchain 需要 MinGW 的 `gcc` 和 `dlltool`（`rusqlite` 的 bundled 特性要编译 SQLite C 源码）。
本机放在 `~/.local/mingw64/bin`，编译前加进 PATH：

```bash
export PATH="$HOME/.local/mingw64/bin:$PATH"
export CARGO_TARGET_DIR="$HOME/.cargo-target/memory-store"   # 仓库在共享盘时，target 放本地
cargo build --release
```

## 设计取舍

| 决定 | 理由 |
|---|---|
| 一切皆文本 | 检索只有一条路径，模型能力升级不用改库 |
| 附件不解包 | OCR/转写/embedding 都是模型的事，库变简单 |
| 懒触发整理 | 不要守护进程；用户无感 |
| LIKE + bigram | 中文 2 字词可查；几万条量级够快 |
| 软删除 | 误删可恢复 |
| 单二进制 | 目标机器不用装任何运行时 |
