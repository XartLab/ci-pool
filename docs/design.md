# ci-pool 是什么，怎么拆

一句话：在一台自己的机器上，仓库写一行 `runs-on: cp` 就有 CI 和合并队列，之后不用人盯。

它由两个结构叠成。给人看的是一棵树，底下算的是一张图。

## 树：一件事怎么被推到合并

每一层由上一层派生，做完往上合。树回答"推到哪了，还差什么"。

| 层 | 是什么 | 谁负责 | 成立的标准 |
|---|---|---|---|
| 0 愿望 | 人想做成的事 | 人 | 人自己说成了 |
| 1 工作项 | 一张 issue | 人或派活的 agent | 判据都勾上 |
| 2 改动 | 一个工作区加一个 PR | 写代码的 agent | 审过、检查绿、合进主干 |
| 3 检查 | PR 上的一个 CI 任务 | **ci-pool** | 跑完，红了有原因和责任方 |
| 4 步骤 | 任务里的一步（装依赖、编译、测试） | **ci-pool** | 需要做的才做，做的时候吃满机器 |

ci-pool 管第 3、4 层，以及第 2 层最后那条"合进主干"的边（合并队列）。第 0、1 层和修红的 agent 不在本仓库。

红不是终点，是一条回到第 2 层的边：失败包（哪一步、哪一行、原因属于谁、怎么复现）交给能修的一方。

## 状态机：一个任务结束后去哪

任务任何时刻只在一个状态。结局由池子自己量到的事实加 GitHub 报的结果决定，不读日志文字，所以工具用什么语言输出都一样（`src/outcome.rs`）。

按顺序问，第一个答"是"的就是结局。每个问题的答案都是量出来的，不是读出来的。

```
GitHub 说成功了吗？          是 → 通过。PR 上的评论改成"全过"。
GitHub 说被取消了吗？        是 → 放下。不动。
槽位是磁盘满结束的吗？        是 → 重跑。清理后池子自己重跑。
池子或机器中途停了吗？        是 → 重跑。
是在自身内存上限被杀的吗？
    上限还能涨吗？           是 → 重跑，上限翻倍。
                           否 → 打回：这个任务需要的内存超过这台机器能给的。
超过时间上限了吗？           是 → 打回：超时。
GitHub 没报结果吗？          是 → 重跑。槽位没了但没人说结果。
都不是                         → 打回：任务正常跑完并且失败，作者处理。

重跑之前再问：
这次运行已经有人重跑过了吗？   是 → 不动。
整次运行结束了吗？            否 → 等。
已经跑了三回吗？             是 → 交给人：PR 上写"需要人看"，附原因。
                           否 → 重跑，PR 上记一行"池子处理了什么"。
```

重跑要等整次运行结束，一次运行最多跑三回，回数用 GitHub 自己的计数，池子重启不会丢。用完还红，记一行日志交给人。

`ci-pool why` 的文字规则表只用于"打回"之后给人看原因，不参与上面的决定。

## 图：一个结果算没算过

树上不同分支会用到同一份东西，所以计算不能按树做。图的节点是"一个动作加它的全部输入"，输入相同就是同一个节点，结果只算一次。

| 节点 | 输入（决定它是不是同一个） | 结果放哪 | 现状 |
|---|---|---|---|
| 下载的包 | 包名加版本 | 共享缓存，35 种工具 | 已做 |
| 装好的依赖目录 | 锁文件加工具版本 | 槽位里保留，checkout 后归还 | 已做，按槽位，不跨槽位 |
| 编译产物 | 源文件内容加工具链 | 共享编译目录，文件时间戳随内容恢复 | 已做（cargo） |
| 一个任务的结论 | 它依赖的那部分代码树加 workflow | 未做 | **缺** |
| 整棵树的结论 | 代码树哈希 | 合并队列的账本 | 已做 |

缺的那一行是最大的一块：现在只有"整棵树一样"才跳过，改一行文档也会把所有任务重跑一遍。

## 机器：有限的三样东西

内存、核、磁盘。规则只有一条：数字从这台机器量出来，不写在配置里。

| 决定 | 现在怎么定 | 应该怎么定 |
|---|---|---|
| 所有任务合计内存 | 宿主 30% 与虚拟机 80% 取小 | 已是推导 |
| 单个任务内存 | 按“仓库 + 工作流文件 + 任务名”各记各的（GitHub 在 runner 起来之前就报任务名）；没见过的任务按这个标签最近任务用量的中位数（同一标签下大小任务混着来，按最大的起步会让小任务白等）；被杀过一次则下一个翻倍起步，只用一次；跑的时候用到上限的 80% 就向池子要，预算有余量就当场加（加一半，不超过预算），没有余量才被杀后重跑 | 已是学习 |
| 并发数 | 配置里写 6 | 由线程扫描曲线和内存峰值求 |
| 每任务线程数 | 类别里写死 | 同上 |
| 合并队列一批几个 | 配置里写 4；`batch_sizing = "results"` 时按近期批的成败升降上限 | 由历史失败率求 |
| 红了重跑几次 | 机器原因最多三回 | 由该测试的历史求 |

## 隔离：谁和谁分开，分到什么程度

任务按"代码是谁放进来的"分三种。前两种跑在同一个用户下，区别只在缓存；第三种换用户。

| 任务 | 用户 | 缓存 | 主目录、`/tmp`、槽位 |
|---|---|---|---|
| 分支上的代码（push、合并队列、定时、手动、发布） | `wsl.user`（默认 `runner`） | 读写 | 主目录共用；`/tmp`、`/dev/shm` 每任务新的；槽位目录里任务丢下的文件开工前清掉 |
| 本仓库的 PR | 同上 | 读得到全部，写入另放（`src/door.rs`） | 同上 |
| fork 来的 PR（`allow_forks = true` 才接） | 每个槽位一个用户 `cp-outN` | 自己的，只在同一仓库的 fork 任务之间复用 | 主目录每次新建；槽位换仓库时工作区和缓存清空；其它任务的目录、`/home`、池子的配置都看不到 |

### 本仓库的人：能防什么，不能防什么

有写权限的人的任务以 `runner` 运行。这个用户在发行版里有免密 sudo（工作流要用），所以它在发行版里就是 root。

- **防得住的是失误**：PR 写坏缓存（写入落在另一层）、上一个任务留在 `/tmp` 或槽位目录里的文件、公开仓库和私有仓库的状态混用、任务跑飞吃光内存或磁盘（cgroup 上限对 root 同样有效）。
- **防不住的是故意**：一个有写权限的人可以在工作流里 `sudo` 后读别的任务的环境变量、改缓存、改 runner 文件。实测见 `ci-pool bench --stress` 第五轮的表：读别的任务的环境、发信号、连它的本地端口都是"能"。
- 这条线和 GitHub 自己的一致：有写权限的人本来就能改工作流、读到仓库的 secrets。池子不在这条线里面再画线。
- 够不着的：Windows 的盘（发行版不挂载）、GitHub 令牌（不进发行版，任务只有一次性凭据）。

`ci-pool doctor` 把这一条按实际状态报出来：`runner` 有没有 sudo、在不在 docker 组。

### 外人的代码：fork 的 PR

做法是换用户，不是加一层沙箱，所以不占内存，也不拖慢自己仓库的任务。

1. **每个槽位一个用户**（`cp-out0`、`cp-out1`……，首次使用时创建）。不依赖这台机器的 `/etc/sudoers` 和 `/etc/group` 写得对不对：槽位启动任务时只给它自己的组，并设 `PR_SET_NO_NEW_PRIVS`，此后它启动的任何程序（sudo、su、带 capability 的文件）都提不了权。
2. **看不到别人**：自己的 `/proc`（`hidepid=2`，只见自己的进程）；别的槽位、缓存、`/home`、池子的配置目录在它的挂载视图里是空目录；没有 Docker 套接字。
3. **什么都不留给别人**：主目录、`/tmp`、`/dev/shm` 每个任务新的；槽位换仓库时工作区和缓存清空。同一仓库的 fork 任务之间复用工作区和缓存（否则每次从零下载），所以一个 fork 的 PR 能影响同仓库下一个 fork PR 的构建，但碰不到有 secrets 的任务。
4. **只跑 `pull_request`**。`pull_request_target`、`workflow_run` 是带着仓库的 secrets 替 fork 跑仓库自己的工作流，池子一律不接。

**任务怎么落到对的 runner 上。** GitHub 把一个 scale set 接下的任务交给该 set 里任意一个空闲 runner，接入方控制不了哪个任务给哪个 runner（`actions/scaleset` README "Job assignment"，提交 `a7e9c70`）。

原先的设计是在"接任务"这一步分流：协议文档说任务要先被接入方接下才会分配（同仓库 `listener/listener.go` 的 `Scaler` 说明），于是让一个 scale set 同一时刻只接一种任务（`sched::pick_acquire`）。**对真实任务量过之后这条不成立**：2026-12-14 接入一个仓库后，每一个任务都是 GitHub 直接分配来的（消息是 `JobAssigned`，一次 `JobAvailable` 都没出现过），池子没有机会挑。所以取任务时的分流、"队列和主干优先、最久的先"在真实环境里都不起作用，顺序由 GitHub 定。`pick_acquire` 仍留着处理 `JobAvailable`，以防 GitHub 在别的条件下发它；没发生过的事不当作保证。

实际起作用的是两层。一，直接分配来的任务到手时记下它是哪一种，scale set 手里有 fork 的任务时，接下来启动的 runner 都是 fork 那一种。二，开工钩子从事件内容再判一次，和槽位的种类不符就不挂缓存、杀掉 runner，结果状态机按"跑错 runner"重跑（`outcome::Why::WrongRunner`）。两种任务同时在一个 scale set 里等的时候，会有任务落到另一种 runner 上，代价是一次重跑；它不会在错的 runner 上执行任何一步。压力测试第六轮两个方向各验证一次。对真实的 fork 任务还没有跑过。

**没隔开的：网络。** fork 的任务和别的任务共用这台机器的网络，能连别的任务在 localhost 上开的端口，也能连发行版能到的地方。`doctor` 在 `allow_forks = true` 时报这一条。要隔开得给每个任务一个网络命名空间并做转发，没做。

**Windows 上的任务。** 要 Windows 本身的任务（`runs-on: cp-win`）不进发行版，直接跑在主机上。隔离只有一样：每个任务关在一个 Windows 作业对象里，作业对象管它的内存上限，槽位结束时把任务留下的进程全部结束。它没有第二个用户，也没有自己的文件视图，同一台机器上的 Windows 任务互相看得见、改得了。所以 fork 来的 pull request 在开工钩子里被拒绝，不看 `allow_forks`；公开仓库和私有仓库的缓存分开；槽位在任务到来之前就选好了，所以一个给整个账号用的槽位（私有仓库在用）不接公开仓库的任务，公开仓库要单独列进 `repos` 才有自己的槽位。CPU 和发行版里的任务用同一张分配表，落成作业对象的亲和掩码（这台机器没有的 CPU 或超过 64 个时不绑）。各种工具的下载缓存指到同一处，和发行版里是同一张变量表。Windows 任务和发行版里的任务用的是两块内存，各有各的预算：Windows 这边取主机的五分之一，并且不超过"主机减去虚拟机上限再留四分之一"。内存不够放下最小的 Windows 类时不建 `cp-win` 这个 scale set，任务留给别的 runner。量到的：一个不停要内存的替身任务在 300 MB 上限下拿到 256 MB，下一块被 Windows 拒绝，计数 1；任务留下的进程在槽位结束时消失；不接任务的 runner 2 秒空闲上限后 3.3 秒被回收。Windows 不杀进程，只拒绝分配；作业对象每拒绝一次发一条消息，槽位数的是这些消息。

## 关系：系统对人保证什么

系统不说"做完了"，只说哪些关系成立、凭哪次观察。每条关系要有一条能重放的观察命令，破了要自己变红。

| 关系 | 观察 | 现状 |
|---|---|---|
| 代码没改，第二次不重做 | `ci-pool bench <仓库>` 冷热对比 | 量过，靠人读数 |
| 一个任务超内存，只有它死 | `ci-pool bench --stress` | 实测通过，程序判定 |
| 任务快到内存上限时，有余量就加而不是杀 | `ci-pool bench --raise`（发行版里），`ci-pool win-check`（Windows 上） | 替身任务实测通过；真实任务未遇到 |
| 任务再多，这台机器仍然可用 | 同上，记录宿主剩余内存和响应 | 实测：最慢响应 85–122 毫秒 |
| 红的任务都有原因和责任方 | `ci-pool why <仓库>` | 写完未跑 |
| fork 的任务碰不到别的任务 | `ci-pool bench --stress` 第六轮，程序判定 | 实测通过；真实 fork PR 未跑过 |
| 仓库退出后不留东西 | `ci-pool clean` | 能列出，未实测删除 |
| 部署是一条命令且可重复 | `ci-pool setup`，`ci-pool doctor` | 本机反复跑过 |
| 真实任务能从头跑到合并 | 无 | **未验证：服务从未启动** |

## 模块各在哪一格

| 模块 | 树 | 图 | 机器 | 关系 |
|---|---|---|---|---|
| discover、onboard | 第 2 层接入 | | | |
| sched、topo、peaks | 第 3 层排队 | | 分配 | |
| slot、缓存表 | 第 4 层 | 包、依赖目录、编译产物 | 上限 | |
| winslot | 第 4 层（Windows 上的任务） | 工具目录 | 上限（作业对象） | |
| admit | 开工前放不放行 | | | 两边的钩子问同一个问题 |
| stamp | 第 4 层 | 时间戳、目录归还 | | |
| queue | 第 2 层合并 | 整棵树的结论 | | |
| diagnose、health | 红的回边 | | | 原因和责任方 |
| explain | 红的回边（可选） | | | 规则认不出的失败，由模型补一句话；不参与任何决定，按仓库开，默认关 |
| bench | | | 曲线 | 观察 |
| upkeep、gc、setup、doctor | | | 回收、限额 | 观察 |

## 这份拆分由工具检查

`.ael/system.k` 写了十个组件、谁可以依赖谁、谁禁止依赖谁；`.ael/guarantees.k` 写了六条保证，各绑定到会因它被破坏而失败的测试，另有两条还没有测试的写成假设。`ael check --strict --depth` 对照真实代码检查，不调用模型。

| 禁止 | 原因 |
|---|---|
| 决策 → GitHub、宿主、客体 | 决策只由数字算出，才能脱离机器测试和重放 |
| 客体 → GitHub | 任务跑的是不可信代码，令牌不进虚拟机 |
| 客体 → 宿主 | 客体只被告知做什么 |
| 队列逻辑 → 队列的 GitHub 实现 | 逻辑对着假的 hub 测试 |

## 加一个设置（Adding a setting）

配置按段一个文件：`src/config/` 下 `host.rs`、`wsl.rs`、`gc.rs`、`class.rs`、`win.rs`、`explain.rs`，根 `mod.rs` 只放顶层键、装入和跨段检查；`[queue]` 的设置只在 `merge-queue/settings/src/lib.rs` 定义一次（`config::Queue` 就是它，`Config::merge_queue()` 只补池独有的 `owners` 和 `state_dir`）。给某一段加一个键，只动两处：

1. 该段的文件：字段、它的文档注释（`ci-pool config schema` 的说明从这里来）、默认值、需要时它自己的检查和测试；
2. `deploy/defaults.toml` 里同一张表下加一行 `键 = 值`。

然后 `ci-pool config schema > deploy/ci-pool.schema.json` 重新生成已发布的 schema（生成物，不手写）。两个守卫测试在漏掉时会直说改哪个文件：`confcheck` 里“Config 的键在 defaults.toml 里没有值”和“已发布的 schema 与结构不一致”。只在这段之外才需要改别的文件的，是真正跨段的规则（写在 `mod.rs` 的 `parse_with`）。

## Keeping the parts apart

So that features can be built in parallel, the program is one crate whose modules fall into parts, and a part may use only the parts to its left:

```
base -> config -> decide -> github -> guest | diagnose -> host -> main
```

| Part | Modules | What it holds |
|---|---|---|
| base | util, log, sha, caches | helpers that know nothing of the pool |
| config | config | the settings in force |
| decide | sched, topo, peaks, outcome, supersede, admit, flaky, junit, vitals, confcheck, simulate, quarantine, testhealth | pure decisions: numbers in, answer out |
| github | gh, scaleset, discover, onboard | everything said to GitHub |
| guest | guest, slot, door, gc, stamp | the Linux half (unix only) |
| diagnose | diagnose, note, explain | why a job went red |
| host | supervisor, settings, wsl, winsys, winslot, setup, upkeep, health, bench, mcp, testscmd | the Windows half (windows only) |
| main | main, cli, cmd | the entry: the command line (`cli` and the commands of each part in `cmd/`) and its dispatch |

`guest` and `diagnose` are siblings and do not use each other. Two rules come on top of the order: `guest` never uses `github` (jobs run untrusted code, the token stays on Windows), and `diagnose` never uses `host`. The queue's crate has its own order: `core`, `depends`, `priority`, `stacks` -> `events`, `stats` -> `gh`, `lib`, `main`.

`cargo test` checks it, on both systems and in CI, from `tests/layering/` (it reads the sources as text, so each half is checked from either system):

| Check | Fails when | Today's exceptions |
|---|---|---|
| layering | a `crate::<module>` use goes against the order, or a module is in no part | `tools/layering-baseline.txt`, one `from -> to` edge per line |
| size | a file has over 800 lines outside its tests, or a function over 150 | `tools/size-baseline.txt`, with their sizes |
| bindings | a source file is reached by no `mod`, or matched by no `impl.glob` in `.ael/system.k` | `tools/ael-unbound-baseline.txt` |
| forge words | a line of non-test code outside the forge part names GitHub (`github`, a REST path, `check run`, `scale set`, `runs-on`, `etag`, `gh::`, `Gh` and the like; comments are not read, strings are) | `tools/forge-words-baseline.txt`, with the number of lines per file |
| hubs | an `impl Hub for T` outside test code, where `T` holds another hub (`Box<dyn Hub>`, `H: Hub`), leaves a method of the queue's `Hub` to its default body, which drops the call | none: write the method and forward it |

Each list is a ratchet: it only shrinks (`hubs` has none). A new exception fails; a listed one that is gone fails until its line is removed; an offender that got shorter fails until its size is lowered, and one that grew fails. Every message names the file and line, the cause and the fix. To fix an edge, move the shared piece down into a part both may use, or pass it in as an argument; then delete its line. A new module goes into a part in `fn parts` of `tests/layering/layering.rs`, and into a component of `.ael/system.k`. `cargo test --test layering -- --ignored --nocapture print_baselines` prints what the four lists would say today. `ael check` still enforces the `forbids` of `.ael/system.k`; the tests above are the whole order. CI also runs the merge queue's own tests (`cargo test --manifest-path merge-queue/Cargo.toml`), which the root `cargo test` does not.

The forge words check keeps GitHub one implementation, so that another forge is one more implementation and not an edit of most files. The forge parts, where GitHub's words belong, are `gh`, `scaleset`, `discover`, `onboard`, `token` of the pool and `gh`, `protect` of the queue; the composition roots, which choose the forge, are `merge-queue/src/lib.rs` and `src/supervisor/run.rs`. Both lists are at the top of `tests/layering/forge.rs` (a future `forge/` directory replaces the first). In every other non-test file a line counts once if it names one of the words, with comments left out and string literals kept, and `#[cfg(test)]` items, `#[test]` functions and `tests/` folders left out. To fix a line, move the code behind the forge trait or into the forge part, then lower the file's number in the baseline. The check reads source text, so it gives the same answer on Windows and Linux.

## 还没有的，按先后

1. 关系由程序判定：`bench` 和 `why` 输出红绿，不靠人读表。
2. 真实任务跑通一次（需要启动服务）。
3. 并发和线程数由曲线求解。
4. 任务级的结论复用（图里缺的那一行）。
5. 失败包按统一格式交出，修复命令是配置里的一行。
