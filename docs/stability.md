# 稳定性等级与弃用承诺

ci-pool 给人用，也给脚本和 agent 读。这一页说哪些形状是承诺、承诺到什么程度、改的时候怎么提前说。改动记在仓库根目录的 `CHANGELOG.md`。

## 承诺的是哪些形状

| 形状 | 在哪里定 | 什么守着它不被悄悄改 |
| --- | --- | --- |
| 命令和参数 | 各命令的 `--help`（`src/cmd/<part>.rs`） | `tools/help-check.sh BIN DIR`：两个构建各写一份，`diff -r` 比对（人跑） |
| 配置键和默认值 | `deploy/defaults.toml`，JSON Schema 在 `deploy/ci-pool.schema.json` | 测试 `the_published_schema_is_the_one_the_struct_makes`、`every_key_of_the_struct_is_in_the_schema_and_in_the_defaults_file`（`src/confcheck.rs`） |
| MCP 工具 | `deploy/mcp-tools-list.json` | 测试 `the_tools_list_is_the_recorded_one`（`src/mcp.rs`） |
| 给程序读的输出 | `--json`、MCP 工具的结果、`status.json`、PR 评论末尾的 report（`v`）、通知的 JSON（`v`，`docs/notifications.md`）、事件日志的行 | 各自的单元测试 |
| 退出码 | 本页最后一节 | — |

给人看的文字不是承诺：不带 `--json` 的输出、日志行、PR 评论和检查的正文都可以随时改写。脚本请读 JSON。

## 等级

| 等级 | 意思 | 怎么认出来 |
| --- | --- | --- |
| 预览 | 能用，但形状可能不经弃用就改或去掉 | 默认关，要在配置里打开或显式调用；列在下面"现在的预览"里 |
| 稳定 | 只做不破坏的改动：加键、加字段、加参数；不删、不改含义。要破坏就先进"弃用" | 承诺的形状里没列为预览的都是 |
| 弃用 | 还能用，直到写明的移除日期；有替代时写明替代 | `CHANGELOG.md` 的 `Deprecated` 一节 |
| 维持 | 只修错，不再加功能，也没有替代；文档保留 | 列在下面"维持"里 |
| 移除 | 不再有 | `CHANGELOG.md` 的 `Removed` 一节 |

## 弃用的承诺

1. 一个稳定的形状要破坏，先在 `CHANGELOG.md` 的 `Deprecated` 下写一条：哪个命令、参数、配置键或字段，换成什么（没有替代就说没有），最早哪天移除。移除日期至少在写下的 90 天之后。
2. 日期推后或提前，也在 `CHANGELOG.md` 写一条，不悄悄改原来那条。
3. 到期移除时写进 `Removed`。配置里还写着被移除的键，`ci-pool config validate`、`doctor` 和监督进程都拒绝这份配置，报出键名、行号和最接近的已知键（`src/confcheck.rs`）。
4. 带版本号的 JSON（PR 评论的 report、通知）要破坏时升 `v`，旧 `v` 按上面的弃用走。

还没做到的（承诺里有、机器还不帮忙的）：用到弃用的键或参数时不会警告，只能看 `CHANGELOG.md`；被移除的键报的是"未知键、最接近的是某某"，没有逐键写明的改法；`--help` 不标等级。

## 现在的预览

- `[explain]`：模型给没有规则认得的失败写一句话。
- `[queue]` 的 `notify_url`、`notify_slack_url`、`notify_command`、`notify_events`：队列事件发出去（`docs/notifications.md`）。通知 JSON 的字段已按 `v: 1` 承诺，预览的是这组配置键。
- `ci-pool queue status --json`、`ci-pool queue show --json` 和 MCP 的 `queue_status`、`queue_show`：字段可能还会改名。
- `ci-pool queue --stats --dogstatsd` 和 `[queue] dogstatsd`：指标名跟着 `--stats --json` 的字段名走。

## 维持

现在没有。

## 退出码

| 码 | 意思 |
| --- | --- |
| 0 | 做完了；检查类命令（`doctor`、`config validate`、`health`）表示全部通过 |
| 1 | 跑完了，但发现了问题：`doctor` 有 FAIL、`config validate` 有不合法的地方、`health` 说 FAIL、发送失败 |
| 2 | 没能开始：参数不对（命令行解析给出），或配置读不进、令牌拿不到 |
| 3、4 | 个别命令自有，含义各不相同：`clean` 读不到它要列的东西是 3，`run` 起不来是 4，Linux 一半的 `gc` 清完仍超上限是 3 |

`3` 以上还没有统一成一张表，脚本只应该依赖 0、1、2。
