# 合并队列的通知和指标

队列每做一件事就在事件日志里记一行（`merge-queue/src/events.rs`）。配置了通知，同一行事件也同时发出去：发到一个网址（JSON）、一个 Slack incoming webhook（一行字），或交给一条命令（JSON 从标准输入进）。都在 `[queue]` 里，默认全关：

```toml
[queue]
notify_url = "https://hooks.example.com/ci-pool"    # POST 下面的 JSON
notify_slack_url = "https://hooks.slack.com/services/..."   # POST {"text": "..."}
notify_command = "pwsh -File D:/hooks/queue.ps1"    # 每个事件跑一次
notify_events = ["landed", "left"]                  # 空：全部
```

发进 WSL 发行版的那份配置（`wsl.guest_config`）没有 `notify_url`、`notify_slack_url`、`notify_command` 和 `dogstatsd`：作业开始的钩子以作业用户的身份读它，作业代码也就读得到，而通知只由监督进程发（`src/config/queue.rs` 的 `guest_copy`）。Windows 上的作业（`cp-win`）和监督进程是同一个用户，读得到原配置。

只有真正落地的队列才有事件可发：监督进程里开着的队列（`enabled = true`）或 `ci-pool queue --write`。`ci-pool queue --once` 这种只说不做的空跑不写日志，也不发通知。

## 事件

`notify_events` 里写的名字就是事件日志里每行的 `e`：

| 名字 | 什么时候 |
| --- | --- |
| `entered` | 第一次看到某个 PR 带着队列标签 |
| `started` | 建好一批，推到测试分支开始测；`retest` 为 true 是失败批切出来的一半 |
| `ended` | 一批有了结果：`outcome` 是 `passed`、`failed`、`timed_out`、`cancelled`、`no_ci`、`superseded`（底分支动了，重建）、`called_off`（有成员离开或来了新提交）、`paused`（队列暂停，恢复后重测）、`yielded`（让给冻结或窗口不拦的 PR 先测） |
| `retried` | 一批失败的作业被重跑（`failed` 为 true），或 CI 被取消后重跑 |
| `flaky` | 一批先失败、失败作业重跑后通过：失败不是真的（测试引擎自己的健康结论），`notify_events` 里写 `flaky` 就会发 |
| `split` | 失败的批切成两半，`first` 先测 |
| `landed` | PR 合进底分支；`tested` 为 false 表示 CI 已在完全相同的内容上通过，没再测 |
| `left` | PR 没合就离开了队列，`reason` 是原因码（`ci_failed`、`ci_timeout`、`ci_cancelled`、`no_workflow`、`known_red`、`conflict`、`called_off`、`withdrawn`、`other`），`why` 是队列写给作者的那句话 |
| `frozen`、`thawed` | 合并被冻结（或队列暂停）、解冻 |
| `conflict` | 队列按 `conflict_resolvers` 的规则处理了一个 PR 的冲突：`lands` 是 `batch`（在批里）或 `push`（推进 PR 分支），`settled` 是结果，`files` 是没能自动合的文件 |
| `freeze_ended` | 用命令建的冻结到了结束时间，从 `holds.json` 里删掉 |
| `holds_reset` | `ci-pool queue holds --reset` 清掉了所有用命令建的暂停和冻结：谁、为什么、清掉了什么 |

写了不认识的名字，配置读不进来（`ci-pool config validate` 会指出是哪一个）。

### 三类通知怎么选

参考实现按"CI 洞察失败""测试引擎健康变化""PR 活动"三族发 Slack；本工具没有规则语言，这三族就是事件日志里固定的几类，`notify_events` 里写名字选择：

- CI 洞察失败 = `ended`（`outcome` 为 `failed` 等）、`retried`、`stopped_early`：队列自己测出来的检查失败。
- 测试引擎健康变化 = `flaky`：批失败、失败作业重跑后通过，失败不是真的。
- PR 活动 = `entered`（进队列）、`landed`（合并）、`left`（没合就离开，带原因）：队列能看到的活动就是带标签的 PR 的这三步。

## `notify_url` 收到的 JSON

每个事件一次 `POST`，`Content-Type: application/json`，2xx 算送到：

```json
{
  "v": 1,
  "source": "ci-pool merge queue",
  "event": "left",
  "queue": "owner/repo@main",
  "repo": "owner/repo",
  "base": "main",
  "t": 1797235200,
  "time": "2026-12-14T08:00:00Z",
  "prs": [4],
  "text": "owner/repo@main: #4 left the merge queue (ci_failed): CI failed on the merged result",
  "data": {"t": 1797235200, "queue": "owner/repo@main", "e": "left", "pr": 4, "reason": "ci_failed", "why": "CI failed on the merged result"}
}
```

| 字段 | 含义 |
| --- | --- |
| `v` | 这个格式的版本，现在是 1；字段只增不改，要改就升版本 |
| `source` | 固定 `ci-pool merge queue`，一个接收端收多个来源时用来分辨 |
| `event` | 事件名，同上表 |
| `queue` | `仓库@底分支`，队列的名字 |
| `repo`、`base` | `queue` 拆开的两半 |
| `t` | 事件的时间，Unix 秒 |
| `time` | 同一时间，RFC 3339，UTC |
| `prs` | 事件涉及的 PR 号，按事件里的顺序；冻结和解冻是空列表 |
| `text` | 给人看的一句话，和 Slack 收到的一样（不带链接） |
| `data` | 事件日志里的那一行原样（`e` 是事件名，其余字段随事件不同，见上表），`ci-pool queue --stats` 也是从这些行算的 |

## `notify_slack_url` 收到的

`{"text": "..."}`，就是上面的 `text`，PR 号写成指向 GitHub 的链接，`&`、`<`、`>` 按 Slack 的要求转义。Slack 的 incoming webhook 直接能收；Mattermost、Rocket.Chat、Discord 的 Slack 兼容地址也能收。

## `notify_command`

每个事件跑一次，Windows 上经 `cmd /C`，别处经 `sh -c`。标准输入是上面那份 JSON；环境变量 `CI_POOL_EVENT` 是事件名，`CI_POOL_QUEUE` 是队列名。退出码 0 算送到；20 秒不结束就被停掉，算失败。标准输出丢弃，标准错误的第一行写进失败的日志。输入由单独的线程写，不读输入的命令也拖不过这 20 秒；命令和它启动的每个进程在这次投递结束时一起停掉（Windows 上它们在一个作业对象里，别处在命令自己的进程组里）：命令已结束、留下的进程还拿着它的标准错误，也只等到 20 秒为止。

## 出错时

通知在自己的线程里发，队列从不等它：

- 一次没送到（连不上、非 2xx、命令非 0 退出或超时），在监督进程日志里写一行 `queue notifications: notify_url failed on the ... event of ... (原因)`。同一个渠道同样的失败不再重复写，再次成功时写一行 `works again`。没送到的事件不重发：事件日志里一直有，`ci-pool queue show <PR>` 能查。
- 积压超过 1000 个事件还没发出去，之后的丢掉，并且写一行说明，直到积压降下来。
- `ci-pool doctor` 检查 `notify_url` 和 `notify_slack_url` 能不能读成一个带主机名的 `http://` 或 `https://` 地址，不能就是 FAIL 并写怎么改。
- doctor 和日志写到地址时只写协议和主机（如 `https://hooks.slack.com`），不写路径和参数：webhook 的路径常常就是它的密码。

## 指标（Datadog 或任何读 DogStatsD 的服务）

`ci-pool queue --stats` 的每个数也能作 DogStatsD gauge 送出：

```toml
[queue]
dogstatsd = "127.0.0.1:8125"   # Datadog agent 的 DogStatsD 地址；空：不送
```

队列在自己的一个线程里每分钟把每个队列最近一天的数送一次（UDP，不等回答，送不出写一行日志、不重复）。事件日志只在启动时读一次，之后的数从队列写下的事件随写随记，只留最近一天的数还用得着的事件；服务器地址第一次送时查，之后只在失败后再查。手动看或送一次：`ci-pool queue --stats --dogstatsd [--days N] [--to HOST:PORT]`，`N` 是 1 到 90（事件日志保留的天数），否则退出码 2。

指标名是 `ci_pool.queue.` 加 `--stats --json` 里那个数的位置，例如 `ci_pool.queue.merged_rate`、`ci_pool.queue.breakdown.queue_time.p95`、`ci_pool.queue.ci_runs.wasted_share`、`ci_pool.queue.exits.ci_failed`。标签：`repo`、`base`、`window_days`。比例是 0 到 1 的小数，时间是秒。

可以从这几条看起：

| 看什么 | 查询 |
| --- | --- |
| 合并率 | `avg:ci_pool.queue.merged_rate{*} by {repo}` |
| 排队时间的 P95 | `max:ci_pool.queue.breakdown.queue_time.p95{*} by {repo}` |
| 时间花在等测试位上的比例 | `avg:ci_pool.queue.capacity_wait_share{*} by {repo}` |
| CI 失败率 | `avg:ci_pool.queue.ci_failure_rate{*} by {repo}` |
| 重跑后通过的比例 | `avg:ci_pool.queue.retries.pass_rate{*} by {repo}` |

告警可以设在 CI 失败率持续高于平时、或排队时间 P95 超过你能接受的时长上。

## 代码

`merge-queue/src/notify.rs`：`payload`、`slack`、`sentence` 是纯函数（测试 `every_event_has_a_sentence_and_the_payload_carries_it_with_the_log_line`、`slack_gets_links_and_text_it_does_not_read_as_markup`），`start` 和 `post` 管发送的线程（测试 `events_go_out_on_their_own_thread_and_only_the_chosen_ones`、`a_webhook_that_never_answers_is_given_up_at_the_limit_and_the_queue_never_waits`），`problems` 是 doctor 的检查，地址只经 `shown` 写出（测试 `an_address_that_does_not_parse_is_named_for_doctor_by_its_scheme_and_host_only`、`a_failure_in_the_log_names_an_address_by_its_scheme_and_host_only`）。命令在 `merge-queue/src/notify/command.rs`（测试 `a_command_that_never_reads_its_input_is_stopped_at_the_limit`、`a_command_that_hangs_is_stopped_with_everything_it_started`、`a_command_that_leaves_a_process_holding_its_stderr_is_not_waited_for_past_the_limit`）。指标在 `merge-queue/src/metrics.rs`：`dogstatsd` 是纯函数（测试 `every_number_is_a_gauge_tagged_by_its_queue`），`start`、`post` 和 `Pusher` 是每分钟送的那个线程（测试 `the_queue_sends_the_last_day_once_a_minute_when_a_server_is_named`、`the_numbers_come_from_the_events_as_they_are_written_not_from_the_logs_each_time`、`the_server_is_looked_up_once_and_again_only_after_a_failure`），`Window` 留下最近一天还用得着的事件（测试 `a_day_kept_from_the_events_as_they_come_gives_the_numbers_of_the_whole_log`）。事件名的列表在 `merge-queue/settings/src/notify.rs`，`kind_of` 把日志的每种事件对上一个名字，没有兜底分支：新加一种事件，不给它起名就编译不过。
