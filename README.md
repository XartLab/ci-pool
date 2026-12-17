# ci-pool

把一台 Windows 机器（加一个 WSL 发行版）变成 GitHub Actions 的 runner 池，外带一个合并队列。仓库写一行 `runs-on: cp` 就接入，删掉就退出；其余的事池子自己管。

同一份代码第二次构建 80.7 秒 → 1.6 秒。任务合起来超出内存预算时，只有超量的任务被杀，主机最慢一次响应 243 毫秒。

把最新 release 里的 `SKILL.md` 发给你的编码代理（Claude Code、Codex，任何有 shell 的都行；这个文件是 release 的附件，里面已经填好了这个仓库的名字，私有仓库也一样），它会自己装好，只在需要你本人动手的地方停下来问你。还没有 release 时，发仓库里的 `skills/ci-pool-install/SKILL.md`：它在没有 release 的情况下从源码构建。

自己装是三步：

1. 从 releases 页面下载 `ci-pool.exe` 和 `ci-pool.exe.sha256`，核对校验和，再用 `gh attestation verify` 核对构建证明（私有仓库用 `gh release download`，先做第 2 步）；还没有 release 时 `pwsh deploy/build.ps1` 自己构建（`D:\tmp\ci-pool-target\release\ci-pool.exe`，Linux 那一半已嵌在里面）。已装好的池子之后用 `ci-pool update` 升级。
2. `gh auth login --web --scopes 'repo,workflow'`。
3. 在管理员 PowerShell 里 `ci-pool.exe setup`。

没有配置也行：`setup` 服务 `gh` 登录的那个账号，在可用空间最多的非系统盘上建目录，机器上没有 WSL 发行版就自己导入一个（Rocky Linux，校验过 SHA-256），最后跑一个替身作业走完整条链路，再打印 `READY:` 和要写进工作流的那一行 `runs-on: cp`。`ci-pool.exe setup --plan` 先说这台机器还差什么、每件事谁来做，什么都不改。每一步打印一行 `PASS`、`FAIL` 或 `SKIP`，`FAIL` 行末尾是修法；修完再跑一遍。配置只有几行（`deploy/template.toml`）。

## 量出来的

都来自 `ci-pool bench`，在一台 32 GB 内存的机器上；`bench --stress` 的每一条都从磁盘和进程状态判定，不看任务自己怎么说。

| 事情 | 结果 |
|---|---|
| 同一份代码再构建一次 | 80.7 秒 → 1.6 秒（缓存和构建目录常驻本机） |
| 一个任务用到自己上限的三倍 | 只有它被杀 |
| 六个任务合起来要 1.5 倍预算 | 一部分被杀，其余跑完；Windows 空闲内存最低 2.1 GB，发行版最慢一次响应 243 毫秒 |
| Windows 这边的进程没了 | 任务的进程 332 毫秒后一个不剩 |
| pull request 写缓存 | 读得到主干写的，自己写的进不了主干的缓存 |
| fork 来的 pull request | 以单独的用户运行：没有 sudo、没有 Docker，看不到别的任务的进程、环境和文件，留下的东西别的仓库和本仓库的任务都找不到 |
| 任务失败后进它的现场 | `ci-pool enter owner/name`：同一个工作目录、用户、环境、缓存和内存上限 |

没隔开的也写在这里：任务之间共用网络，fork 的任务能连到本机端口；同一个仓库的任务互相信任。细节和依据在 `docs/design.md` 的“隔离”一节，`ci-pool doctor` 报告这台机器上的实际状态。

## 日常

| 命令 | 回答的问题 |
|---|---|
| `ci-pool` | 在不在跑，在跑什么，有什么要人处理 |
| `ci-pool doctor` | 哪一环坏了，怎么修 |
| `ci-pool report` | CI 的时间花在哪，改哪里最值 |
| `ci-pool why owner/name` | 最近为什么红 |
| `ci-pool enter owner/name` | 进到这个仓库上一个任务的现场 |
| `ci-pool bench owner/name` | 这个仓库冷、热各多久 |
| `ci-pool clean` | 这套东西占了什么；加 `--apply` 才删 |

要人处理的事只出现在一处：配置里 `health_repo` 指的那个仓库的一张 issue。有事时它打开，每件事一行、带修法；事情没了它自己关上。

## 它自己做的

- 找仓库：每 10 分钟看一遍配置里的账号，谁的工作流写了 `runs-on: cp` 就服务谁。
- 要 Windows 本身的任务写 `runs-on: cp-win`：直接跑在这台机器上，每个任务关在一个 Windows 作业对象里，内存上限由它管，任务留下的进程随它一起结束。Windows 上的任务共用一个用户和文件，所以 fork 来的 pull request 不在那里跑。
- 槽位从私有仓库切换到公开仓库或反向切换时，Linux 和 Windows 都会清空旧工作目录。升级后，只有旧标记的槽位也会先清理一次。清理失败时，池子不会启动 runner。`ci-pool` 的排队原因和 `ci-pool doctor` 会显示出错路径和修复建议。解除占用或修复权限后，下次任务清理成功才会清除故障记录。
- 如果磁盘已满，连故障记录都写不进去，`ci-pool doctor` 会报告槽位所在文件系统空间不足。对于仍在排队且能唯一确认的任务，池子会在 GitHub 的对应提交下留言，附上任务链接、拒绝启动的原因和修复建议。本机路径只在本地显示。GitHub 在分配任务前没有可写的任务日志。如果无法确认任务或没有留言权限，`ci-pool doctor` 会说明原因。
- 定并发：内存预算来自本机内存，每个任务的内存和核数从它过去的运行里学。任务的先后由 GitHub 定：它直接把任务分配过来，池子决定的是同时跑几个。
- 省掉白跑的：同一个 pull request 推了新提交，旧提交的运行被取消。
- 收拾：仓库不再写这一行，它的监听和 scale set 被删掉；GitHub 不再接受当前的 runner 包时，换成最新的（校验过哈希）。

## 文档

- `AGENTS.md`：部署、接入、排障的操作说明。
- `docs/design.md`：结构、隔离边界和每个决定的依据。
- `docs/product.md`：人和 agent 看到的全部界面，逐项标了“已实现并量过”还是“还没对真实任务验证”。
- `docs/merge-protections.md`：Mergify 的合并保护里哪些用 GitHub 现成机制做、哪些不做。
- `docs/mergify-parity.md`：Mergify 的全部能力，我们各做到哪、按什么顺序做。
- `CONTRIBUTING.md`：怎么改这份代码。
