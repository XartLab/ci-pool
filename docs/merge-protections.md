# 参照：Mergify Merge Protections 里能直接用的

读于 2026-12-15。读了 Mergify 文档的 Merge Protections 各页（总览、设置、内置保护、自定义规则、自动合并）和 GitHub 文档里的 issue 依赖、规则集、堆叠 PR。只读文档，没对真实 GitHub 跑过。

## 结论

Mergify 把"能不能合"做成一个汇总检查加一门条件语言。我们不要条件语言：GitHub 自己已经知道一个 PR 差不差审批、被谁阻塞，让队列去问它，比重写一遍规则可靠，也少一种要学的语法。每一项都先用 GitHub 现成的机制，做不到的才自己写。

## 逐项

| # | Mergify 的做法 | 我们用的现成机制 | 现在 | 没量的 |
|---|---|---|---|---|
| 1 | 每个 PR 上一个汇总检查 `Mergify Merge Protections`，规则全过才绿 | 提交状态 API 写一个 `merge-queue` 状态：被拦时 pending 并写原因，合入时 success，被踢出时 failure | #5 | 状态写入要不要比 `repo` 更多的权限（细粒度令牌要 commit statuses: write） |
| 2 | 审批：自动加上 GitHub 规则集要求的审批人、"最近一次 push 要被批准" | GraphQL 的 `reviewDecision`，它已经把规则集、CODEOWNERS、最近 push 审批算在内 | #5 | 没有任何审批规则的仓库里它是不是空 |
| 3 | `Depends-On` 写在 PR 描述里 | 没有现成机制：GitHub 的 issue 依赖接口不收 PR 当被依赖方（实测 `POST /repos/{o}/{r}/issues/{n}/dependencies/blocked_by`（n 是 PR 号） 回 `422 Source issue may only be an issue`，而对 PR 号的 `GET` 永远回 `200 []`）。所以和 Mergify 一样读 PR 描述里的 `Depends-On:` 行，再用 `GET /repos/{o}/{r}/issues/{n}` 看对方是否还开着 | #7 | 对真实 GitHub 没跑过；Mergify 要求两个仓库同属一个账号，我们不限 |
| 4 | 定时冻结（freeze）、`Merge-After` | 一张打了 `merge-freeze` 标签的 open issue（#6）；定时冻结、暂停和合并时间表见 `docs/product.md` 界面四（#72），用固定设置项（`days`、`hours`、`timezone`、`base`、`labels`、`authors`、`starts`、`ends`），不写条件字符串 | #6、#72 | 无 |
| 5 | `auto_merge_conditions`：只对某类 PR 自动入队（例如某个机器人作者） | 入队本来就是贴标签：要自动，就让工作流给这类 PR 贴标签，不加代码 | 不用做 | 无 |
| 6 | 自定义规则语言：`if` 加 `success_conditions`，可嵌套 and/or/not | 不做（决定七）。能表达的都已经在 GitHub 规则集、CODEOWNERS 里；合并时间表和冻结要的"哪些 PR、什么时候"用固定的、有类型的设置项写，全部写出的都要成立，所以没有可以嵌套的表达式，也就没有解析器可以被深层嵌套压垮 | 不做 | 无 |
| 7 | 内置的"配置文件被改"保护 | 我们没有放在仓库里的队列配置，没有对应物 | 不适用 | 无 |

## 没做、也没有现成机制的

- **谁贴的标签。** 贴标签要 triage 权限，triage 不等于能合并。目前队列不看谁贴的，信任等于"有权限贴标签的人"。fork 的作者贴不了。要收紧，用规则集或 CODEOWNERS 要求审批，而不是在队列里写名单。想按账号放行某个 agent，也是让它的账号有贴标签的权限，并让它的 PR 过同样的审批。
- **队列本身要在规则集里当绕过角色。** 队列是直接移动基线分支的引用来落地的，要求"必须经 PR 合并"的规则集会拒绝这次更新，除非队列的账号在绕过名单里。这是从代码读出来的（`merge-queue/src/gh.rs` 的 `fast_forward`），没对真实规则集验证。绕过之后 GitHub 自己的审批规则就不再约束队列，所以第 2 行的 `reviewDecision` 检查才是必要的，不是多余的。
- **堆叠 PR。** GitHub 原生堆叠 PR 已公测，并说明"合并队列感知"，合并底部的 PR 后其余分支自动变基。但 GraphQL 的 `mergePullRequest` 不支持堆叠 PR，而我们是移动引用而不是调用合并接口，所以对堆叠 PR 的行为没有对真实 GitHub 验证。队列现在按自己的做法认栈（底分支链加 `Depends-On` 标记，或读 `GET /repos/{o}/{r}/stacks`），整栈自下而上进同一批、一次快进；合并后把上面那个的底分支改回队列的底分支（`merge-queue/src/core/stack.rs`），栈内的 `Depends-On` 不再单独拦（第 3 行仍管栈外的依赖）。
- **规则集启用状态。** 规则集的强制状态可以在"启用 / 评估 / 停用"之间切换而不用删除，可以当作冻结的另一种做法。没采用：要管理员权限，而且会影响所有人，不只是队列。

## 为什么用提交状态，不用检查运行

Mergify 的汇总是一个检查运行。检查运行要以 GitHub 应用的身份创建；队列现在用的是一个令牌，提交状态 API 允许外部服务给提交打状态，令牌就够。这一条是 GitHub 文档的说法加我的判断，没有验证过令牌写检查运行被拒的实际表现。

## 来源

- https://docs.mergify.com/merge-protections
- https://docs.mergify.com/merge-protections/setup
- https://docs.mergify.com/merge-protections/custom-rules
- https://docs.mergify.com/merge-protections/builtin
- https://docs.mergify.com/merge-protections/auto-merge
- https://docs.mergify.com/changelog/2026-06-02-honor-github-ruleset-required-reviewers/
- https://docs.mergify.com/changelog/2026-06-19-merge-protections-honor-githubs-require-approval-of-most-recent-push/
- https://docs.github.com/rest/issues/issue-dependencies
- https://docs.github.com/en/rest/repos/rules
- https://docs.github.com/en/pull-requests/get-started/about-stacked-prs
