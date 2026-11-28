# adapters

核心库（`../src`）只负责存取。这里放的是各种使用方的适配层。

## 约定

- 每个适配层一个子目录
- 只调用 `memory` CLI，不直接读写数据库
- 不要把具体项目的东西写进来（这里是模板）

## 已知要处理的通用问题

| 问题 | 做法 |
|---|---|
| 会话内重复注入 | 维护 `Set<injected_id>`，query 用 `--exclude` |
| compaction 后记忆丢了 | 监听压缩事件，清空已注入集合 |
| 用户说「记住这个」 | 直接 `memory add`，不走 stage |
| 会话结束 | `memory stage <会话文件>` |

## 目录（按需创建）

```
adapters/
├── pi/        pi 扩展
├── mcp/       MCP server
└── http/      本地 HTTP API（可选）
```
