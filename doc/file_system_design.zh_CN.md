# Qubit FS 架构与恢复契约

[English design](file_system_design.md) · [用户指南](user_guide.zh_CN.md)

本文描述 ^0.6 的设计，明确区分应用策略、提供者能力、发布事实和资源所有权。
基线为 Rust 1.100.1、edition 2024；默认 feature 集为空，异步 API 通过 `async` 显式启用。

## 分层与所有权

```mermaid
flowchart TD
    App[应用] --> Facade[FileSystem / AsyncFileSystem]
    Registry[rs-fs-registry 配置与解析] --> Facade
    Facade --> SPI[qubit_fs::spi 请求与会话]
    SPI --> Adapter[提供者适配器]
    Adapter --> Native[原生实现 / 提供者 SDK]
    Testkit[rs-fs-testkit 契约测试] --> Facade
```

门面负责确定性校验、限制、错误上下文、打开结果身份检查、outcome 校验和有界组合操作。
SPI 定义扩展点，适配器转换逻辑请求与原生结果，不虚构保证；原生库负责操作系统或 SDK 行为。
registry 负责选择提供者和配置，不接管文件系统算法。testkit 通过公共门面操作，并借助提供者
自己的观察探针获取证据。

核心不依赖本地后端、registry 发现机制、网络 SDK 或执行器。公共值类型按 read/write/copy/
directory/temp 等领域组织，私有辅助类型归属对应领域。同步与异步实现共享能够证明一致的
策略规则，各自保留操作状态；不引入通用操作引擎。

## 已配置文件系统、名称与信任边界

同一提供者可以创建根目录、bucket、endpoint 或凭据不同的多个文件系统。资源身份包含文件
系统身份和逻辑路径；单独的 `Path` 不能表示任意跨文件系统资源。registry 解析将门面、逻辑
路径和规范 URI 绑定在一起。

`Path` 区分层级路径与保留原始文本的对象键语义。门面校验绝对／相对形式及路径、分量限制。
本机路径转换由 local adapter 处理，包括非 UTF-8 和百分号转义；核心路径解析无法单独落实
本机根目录权限边界。
层级根 `/` 追加子项时不会多插一个分隔符；字面对象键保留原文，因此 `/` 追加 `x` 会得到
`//x`。追加不会重新解析或规范化 provider 文本。

`Uri` 是结合文件系统上下文解释的规范文本，不携带 secret。它允许仅含用户名的 authority，
拒绝密码、敏感查询字段和 fragment。`ConnectionUri` 用于配置入口，在受控边界保留原文访问
能力，但输出时脱敏。显式策略可增加敏感名称，不能削弱标准底线。提供者私有凭据必须在构造
规范 URI 前消费；未脱敏文本不能进入诊断、metadata、序列化或缓存键。

## 属性、原语分派与返回封装

`FileSystemSpi::properties()` 及异步版本返回 `ProviderProperties`，包含稳定身份、
`ProviderOperations`、声明能力、限制、路径约束和符号链接策略。门面捕获该快照并推导面向
应用的 `FileSystemProperties`。属性保持不可变，读取不执行 I/O。

声明的 capability 依赖关系如下：

| 派生 capability | 必需的基础 capability |
| --- | --- |
| `RangeRead`、`ConditionalRead`、`ChecksumValidation` | `Read` |
| `Append`、`ConditionalWrite`、`AtomicReplace`、`DurableWrite` | `Write` |
| `RecursiveDelete`、`ConditionalDelete` | `Delete` |
| `AtomicRename`、`DurableRename` | `Rename` |
| `ServerSideCopy`、`AtomicFileCopy`、`AtomicTreeCopy`、`DurableFileCopy`、`DurableTreeCopy` | `Copy` |

这张表展开后正好对应 `CAPABILITY_DEPENDENCIES` 中的 16 对关系。Conditional 派生能力
要求基础能力至少可支持；Guaranteed 派生能力则要求基础能力也是 Guaranteed。
`ProviderProperties` 是 provider 的声明，`FileSystemProperties` 是门面校验后对应用
暴露的有效视图。`ProviderOperations` 决定原语分派，capability 描述语义保证。

具体原语是否存在与有效能力是不同事实。分派查看 `ProviderOperation`；某个组合操作可以
在没有原生 fast path 时仍然可用。例如，原生复制不存在或明确无副作用地拒绝后，普通文件
复制可使用符合条件的 reader/writer 原语。声明能力却缺少必需原语会被拒绝，每次操作仍需
校验请求中的可选和 required 保证。

`qubit_fs::spi` 请求携带经门面校验的路径和已解析选项。提供者返回封装对象，而不是自行
构造应用句柄。`stat` 返回 `FsResult<StatResponse>`，将 metadata 与所描述路径绑定，
门面检查路径后才暴露 `FileMetadata`。reader、writer 和临时资源的打开结果携带身份信息，
门面校验后才会转为门面拥有的句柄。目录流由请求 scope 和选项约束；门面逐项校验返回路径。
目录流 SPI 不提供可供门面校验的打开身份。

调用流程为：校验请求 → 检查能力和限制 → 调用提供者原语 → 校验适用的打开身份、条目路径
和 outcome → 补充类型化结果的上下文。提供者返回不合法的成功结果属于契约违例，不能因此
虚构成功的 fallback，也不能重复执行可能已经发布的操作。

## 托管提交归属

旧的直接 facade 方法使用 facade 自身的 SPI 和缓存属性，确定性预检由 facade 负责，且仍是非托管调用。
托管 facade 的 `submit_*_in` 则接收显式 provider 和活动 parent scope。provider 负责准备及 provider 专属预检，
manager 决定准入，并将子项登记在该 parent 下。已关闭的 parent 会在认领前拒绝操作，拒绝时返还 owned request。
准入后发生的停止会传播给子项，但不能证明 provider effect 已回滚。这些入口不会用 facade 的 SPI 或缓存属性
替代显式 provider。

绑定接收的 manager view 决定提交目标：传入 `FsExecutionBinding::new` 的根 manager view 提交到 manager 根级；
传入的 `scope.manager()` 则保留该 view 表示的 parent 目标。`with_group` 在当前目标上叠加 service group 归属，
包括 parent 目标。另一个入口是 facade 的 `submit_*_in`：它接收活动 parent scope 参数，并将子操作提交到该 scope 下。
用户指南示例明确将其 manager 标为根 manager view；需要 parent 归属时，可绑定 parent manager view，或向 facade 入口
传入 scope。文件系统 crate 不创建替代 manager 根，也不保留借用的 scope。

## 发布事实与失败状态

发布、源／暂存清理和恢复句柄所有权分别建模。错误保留 operation、provider 和路径上下文。
流错误恢复内部携带的文件系统上下文，不依赖格式化底层错误消息。`exists` 只将 `NotFound`
转换为 false。

托管效果由 `FsEffectReservation` 唯一发布最终 `FsEffectFact`；observer 只读取快照并等待。
状态通过 `reservation.publish(FsEffectFact::State(state))` 发布。每个存活的异步等待 future 按自身身份
拥有一个私有注册；再次 poll 会替换其 waker，不同 future 则保持独立注册。future 被 drop 或变为 ready 时注销，
替换的旧 waker 会释放。发布在锁内移除注册，再于解锁后唤醒，因此回调不会在注册锁内执行。注册数量受存活等待
future 数量约束，不会随总 poll 次数累积。

最后一个 reservation 在快照仍为 pending 时释放，快照会变为 `FsEffectSnapshot::Closed`，最终等待返回
`FsEffectObservationError::PublisherClosed`。这表示无法取得最终事实，provider effect 仍未知。

打开 writer 失败采用保守规则：

| 打开证据 | 整次 write | 整次 copy |
| --- | --- | --- |
| 调用提供者前的门面拒绝 | `NotPublished` | `Unchanged` |
| 明确 `Unchanged`，且没有不确定 kind/effect | `NotPublished` | `Unchanged` |
| 缺失 effect、`Applied`、`PartiallyApplied` 或不确定证据 | `Indeterminate` | `Indeterminate` |

`Indeterminate` 错误类型优先于矛盾的 unchanged 注记。打开步骤的副作用可能是创建父目录
或暂存资源，因此 `Applied` 不能证明请求数据已完整发布。原始 effect 继续保留供诊断。
`AlreadyExists + Skip` 只有明确的 unchanged 证据才成功。默认不支持的 SPI 打开实现不执行
I/O，因此标记 unchanged。适配器可以注记纯路径／选项转换失败，不能仅凭错误名称注记未知
原生 I/O。

该规则仅用于打开阶段。提交继续保留 `RetryableNotPublished`、`NotPublished`、`Published`
或 `Indeterminate` 等阶段状态；copy 还可表示部分发布。只有 `RetryableNotPublished` 才允许
显式再次提交；`NotPublished` 是终态，只允许对保留的 writer 执行 abort，以释放该 writer
仍持有的会话或暂存资源。替换已有 `/report` 的暂存写入若在发布前失败，旧 `/report` 仍然
完整；清理时不能按目标路径删除它。`Published` 不应重发，`Indeterminate` 需要核查。
后续保证校验或清理失败，不能抹去已确认的发布。没有 writer 或清理成功均不能证明目标没有
副作用。write/copy 失败不会触发隐式重试。

对于流式复制，已打开的 `WriterState::Open` 不足以证明目标隔离。在确认 commit 或 abort 结果前发生读取、
写入或 deadline 错误时，失败状态为 `Indeterminate`，即使没有确认写入字节也一样；commit 失败采用 provider
的类型化 `WriteFailureState`。`Unchanged` 必须有明确的未发布证据。失败后的恢复或 abort 不会改写原始复制失败
的状态和统计快照，后续清理事实应单独处理。不能只凭尚未 commit 推断可安全重试。

同步和异步 writer 另外独立保留两项事实，不改变 `WriterState`：
`has_confirmed_publication()` 是针对明确发布证据的单调历史，`cleanup_state()` 记录清理进度。
发布历史为 `false` 不能证明没有副作用。提交成功、提交失败状态为 `Published`，或 abort 返回
`Published` 都会确认发布历史；后续清理不能撤销它。任意成功 abort 都将清理标记为完成，
清理错误或 poll 后取消会留下 `Indeterminate`；未轮询的异步 abort 不改变这两项事实。
Drop 是否清理仍由既有生命周期状态和清理完成条件决定。

## 拥有请求的异步整文件写入

公共入口消费 `Path`、`Vec<u8>` 和 `WriteOptions`，返回
`Result<AsyncWriteAllOperation, AsyncWriteAllOperationFailure>`。operation 持有低成本的
文件系统 clone，不带借用生命周期。打开未返回 writer 时，`filesystem()` 和 `path()`
仍可用于核查。

```mermaid
stateDiagram-v2
    Ready --> Running: 首次轮询 execute
    Running --> Completed: 提交成功
    Running --> Failed: 显式失败或取消
```

只有 `Ready` 允许执行。丢弃未轮询的执行 future 仍保持 Ready；执行开始后取消则记录
`Failed(Indeterminate)`、已确认字节数和已取得的 writer。打开期间取消即便没有 writer，
也需要核查。重复执行返回 `InvalidState`，不改变历史事实，也不再次调用提供者。

执行过程借用 operation 中的 payload，不会将其移入 future。取消或失败时保留完整 payload 分配；
`remaining_bytes()` 只是已确认写入之后后缀的借用视图。只有 provider 认可所保留 session 可续写，且确认偏移
可信时，才能据此恢复；后缀视图本身不能证明重试安全。计数只包含成功写调用返回的确认字节，包括短写，
不猜测 Pending 或错误调用的写入量。成功时先保存计数，再释放已提交 writer 和原始 payload 分配。失败时保留
必要的 writer，已发布但仍需清理的失败也不例外。取走 writer 即转移恢复责任；后续恢复不改写 operation
的历史快照。Debug 不输出 payload 或 provider session。旧异步 `write_all` 和错误包装已删除；同步
`write_all` 保留自然的同步所有权模型。

异步 copy 遵循相同的所有权原则，并保留自己的复制统计。两种操作共享打开证据判断，不合并
领域状态。Drop 不启动运行时，也不确认异步网络清理；应用必须在显式清理期间保留恢复所有权，
同时保存主错误和清理错误。

## 复制、列举、期限与保证

原生 `try_copy` 可以完成、明确无副作用地拒绝，或失败。前两种结果才允许直接成功或执行
符合条件的 fallback。fallback 是有界的文件或对象流式传输。要求原子性并不一律排除流式回退：
使用 `Fail` 冲突策略时，`CopyOptions::validate_against` 接受所需的 `AtomicFileCopy` 能力，且目标
writer 支持 `AtomicReplace`，原生路径无副作用地拒绝后仍可回退；仅有 `AtomicReplace` 不足以通过
复制预检。门面向 `CreateNew` writer 传递 Required 原子性，并在提交后核验实际原子性。
`Skip` 与 Required 的组合、`Overwrite` 仍不能回退；要求服务端或持久复制、目录树复制、元数据保留、
创建父目录、continue-on-error 和改变符号链接策略仍受原有限制；实际源必须是文件或对象。

流式回退先 stat 源，并在打开 reader 前拒绝不支持的元数据或已知长度超出配置预算的情况。打开 reader 后，
若其提供 metadata，则优先采用；否则复用 stat 结果。目标 writer 打开前会再次校验所选 metadata，成功复制统计
使用其中的资源类型。Provider 无须提供 reader metadata。字节预算限制实际传给 writer 的字节；若读取到的一个
数据块会超出预算，该块可能已从源读取，但会在写入前被拒绝。这些检查不保证 stat 与打开调用之间源身份持续不变。

Required 原子性不等于持久性。在可静态判定时，不可能满足的要求应在副作用前拒绝。
必需的服务端复制若不受支持，会在分派前拒绝。`ServerSideCopy` 为 Conditional 时允许尝试，
但完成 outcome 仍须报告 `CopyMethod::ServerSide`，不允许流式回退。
`max_entries` 是由 provider 在处理源条目前落实的预算。门面对已完成资源数与 skipped 做
checked-add 下界检查，并单独检查 failed，因为汇总字段不能证明它们互斥；overwritten 不重复计数。
这些统计无法证明 provider 实际扫描的总条目数。
writer 若以非原子方式发布，门面会返回 provider 契约违例并保留 `Published` 事实；不得重试或回滚
这次复制。

copy deadline 是从 operation 构造起累计的协作式预算，在提供者调用和流式阶段前后检查。
它不能打断任意 Pending future。提供者错误仍为主错误；已确认发布后的超时保留发布事实和
成功统计。符合 Skip 条件的操作若在成功出口超时，会以错误返回，同时保留 skipped 计数及
已知发布状态；调用方不能将该错误解释为完成复制。

`NonSensitiveMetadata` 在加入时按标准策略拒绝敏感键名，并在自动 `Debug` 输出中隐藏值，但会原样
保存值。通过访问器读取值不代表它可以安全记录。Provider 在保存诊断前清洗原生错误、URI 和 SDK
输出；应用显式导出值前遵循自身策略。

`CopyMethod::Streamed` 仅表示门面拥有的流式回退，provider 不得在已完成的 `try_copy` outcome 中
返回它。Provider 自行完成客户端流式传输时报告 `CopyMethod::Native`；`Clone`、`ServerSide` 和
`Mixed` 分别保留其对应的 provider 策略分类。

目录流逐步返回条目，可能在已经处理部分条目后失败，不提供快照保证。`Subtree` 保留层级
边界；`LiteralPrefix` 相对于 `ListScope::Path` 匹配原始对象键文本，
对于 `ListScope::Namespace` 则匹配完整逻辑键，不解码或规范化键。
层级路径的 `Subtree` 选择指定路径及其后代；`recursive = false` 不会取消过滤范围，
`max_depth` 则按列举根目录限制返回的后代深度。
无过滤器时，非递归列举将后代限制为直接子项；提供者也可能返回列举根自身。
应用递归处理返回的目录时，应跳过路径等于列举根的条目。
list/copy 的符号链接覆盖策略仅对本次操作生效。

丢弃已经 poll 的 `AsyncDirectoryStream::next_entry_async()` future 会使流进入 `Failed`，因为
提供者可能已经前进。后续读取返回 `InvalidState`，不会再次调用提供者。SPI 不承诺回退或续传；
重新打开流后，由应用自行去重或对账。重新列举没有快照、稳定顺序或结果不重复的保证。
同步 `DirectoryStream::next_entry()` 会在当前调用中完成，没有丢弃 future 的取消边界。

原生复制返回 `Declined` 就授权门面执行流式回退，因此必须没有外部变更，也没有遗留清理责任。
已变化或效果不确定时必须用 `SpiCopyFailure` 表示。即使
`PersistOutcome::cleanup_state()` 为 `ResidualTemporaryContainer`，成功发布仍然成功；调用方不得
重复发布或移除已发布目标。portable API 不提供私有容器清理重试，也不承诺 provider 后台处理。
`include_metadata = true` 时，条目缺少 metadata 会使列表失败。同步目录流首次观察 EOF 时返回
`None`，之后读取返回 `InvalidState`；流失败后必须重新打开。

原子性与持久性独立。`WriteOutcome`、`RenameOutcome`、`CopyOutcome` 报告实际 durability，
以及适用的原子性、发布／复制方法和 metadata。`PersistOutcome` 报告发布与清理，没有
durability 字段，持久化成功不能证明已完成持久同步。
`PersistOptions` 默认不覆盖目标、要求 `AtomicityRequirement::Required`、保留
`MetadataPreservePolicy::Portable`，且不创建父目录。Required 原子性不代表持久性；业务能接受
较弱原子性时可显式请求 `AtomicityRequirement::Preferred`，但不保证持久化成功。required
保证会在可行时于分派前检查，并在完成后根据 outcome 校验。rename 是同一文件系统的原语，
不是跨文件系统 move 协议。

元数据保留策略选择的是请求类别，不是可移植的逐字段保证。provider 应分别说明每个 copy 或 persist 操作的
必需保留、尽力保留和排除字段。`CopyOutcome` 记录 provider 声明的类别，门面只校验类别，不逐字段验证目标；
`PersistOutcome` 不提供字段级保留证据。详见 [provider 元数据契约](provider_guide.zh_CN.md#元数据保留)。

## 临时资源

临时文件和目录句柄拥有清理责任，提供显式 `cleanup`、`keep`、`persist`。创建子资源时校验
相对路径，防止逃出所拥有的临时命名空间。支持的 Drop 清理仅尽力执行，不能替代完成确认。

同步 `TempFile` 和 `TempDirectory` 仅在 `Owned`、`CleanupRequired` 状态下由 Drop 在当前线程调用 provider
cleanup；该操作可能阻塞，清理错误会被忽略。需要确认结果时应显式调用 `cleanup()`。若清理失败后状态仍为
`CleanupRequired`，Drop 可能再次尝试。处于 `Cleaned`、`Persisted`、`Kept`、`Indeterminate` 状态时，门面不会
在 Drop 中调用 session cleanup。异步和 rejected 句柄仍遵循各自的取消及恢复行为。详见[用户指南](user_guide.zh_CN.md#临时资源发布后的清理)。

请求指定 parent 时，门面还会在校验 filesystem 身份和资源 kind 后验证返回位置。层级路径必须
是组件级严格后代；provider 可将相对 parent 投影为保留相同组件前缀的绝对逻辑路径，绝对 parent
则要求返回绝对路径。对象键必须以原始 parent 文本开头，允许返回路径等于此前缀。ProviderSpecific
语义及没有 parent 时不推断位置关系。该词法关系不构成本机文件权限或符号链接边界。

`PersistOutcome` 区分私有容器清理成功（`Complete`）与发布成功但仍有私有残留
（`ResidualTemporaryContainer`）。后者不代表发布失败，也不表示已发布源仍由句柄控制。outcome
保留键名通过敏感性检查的诊断信息，值原样保存；provider 负责在保存前清洗值。portable API 不提供私有容器定位或
清理重试。句柄进入 `Persisted` 或 `Kept` 后即为终态，后续 `cleanup`、`persist` 和 `keep` 调用都会被拒绝。

| 持久化失败状态 | 目标事实 | 源责任 |
| --- | --- | --- |
| `NotPublished` | 未发布 | 保留 |
| `NotPublishedSourceIndeterminate` | 未发布 | 变更权限不确定，只能只读核查 |
| `NotPublishedSourceCleanupRequired` | 未发布 | 只允许清理残留资源 |
| `NotPublishedSourceReleased` | 未发布 | 已释放 |
| `PublishedSourceRetained` | 已发布 | 保留 |
| `PublishedSourceIndeterminate` | 已发布 | 变更权限不确定，只能只读核查 |
| `PublishedSourceReleased` | 已发布 | 已释放 |
| `Indeterminate` | 不确定 | 需要核查 |

Provider 报告本次尝试的 publication，门面则保留整个生命周期的恢复快照。例如，资源此前
已经发布后，重试在 provider I/O 前被拒绝并不构成本次发布，但门面错误仍可能保留先前的
`PublishedSource*` 状态和 `publication_target()`。反过来，provider 对后续调用报告
`NotPublished` 也不能抹去历史目标。即使后续请求使用不同目标、路径校验失败、cleanup
失败或异步生命周期 future 被取消，已经确认的目标仍被保留。源资格不确定后，普通错误
不能把它改成可清理或重新拥有；路径校验失败也不能恢复所有权。`PersistOutcome` 记录实际
发布与清理信息；源释放不能与目标回滚混为一谈。

## 验证与维护

核心测试覆盖打开证据和 Skip 的同步／异步一致性、短写与失败、成功计数、空数据、取消阶段、
重复执行和恢复所有权。Pending 测试使用可控 poll，不依赖 sleep。testkit 的异步写入目录
要求 owning-operation、repeated-execute 和 open/write/flush/commit 取消证据。
提供者必须通过 `WriteCancellationProbe` 确认阶段到达。Write 能力不可用时，这些检查
不适用；声明 Write 能力但缺少阶段确认探针时，记录带非空原因的 `SkippedOptional`。
默认 `run.assert_satisfied()` 接受这些可选跳过；已执行探针失败仍会令运行失败。缺少
适用探针时，`run.all_applicable_checks_verified()` 为 false。若发布要求某个可选探针
必须有证据，使用 `run.assert_satisfied_with(&[check_id])` 显式要求。这些 `run` 方法
包含执行与清理结果；仅报告证据的检查不包含它们。同步目录不登记异步要求。

文档检查器会将指南中的标记代码片段作为文本与 `tests/fixtures/documentation_examples/src` 下
已入库的示例源文件比对；它不会编译或运行这些示例。独立的 `tests/fixtures/core_consumer` 包是对
core 同步公开 API 的 Cargo 测试。两项检查都不运行 local adapter，也不验证异步恢复。Rustdoc 构建、
可执行示例集成和包内链接检查分别提供独立证据。默认／全 feature 测试、下游集成、benchmark、
fuzz 编译和实际覆盖率也提供其他证据。不能降低覆盖率门槛掩盖
行为缺口；部分检查通过不等于全部平台或全仓库合规。

维护范围集中在策略／生命周期辅助逻辑和已声明的公共契约。恢复改造不引入通用操作引擎、
提供者运行时，也不重写原生 I/O 算法。

## 列举范围与有界读取

列举层级目录或平面键前缀时，传入 `ListScope::Path(path)`；列举整个已配置的平面
命名空间时，传入 `ListScope::Namespace`。层级文件系统拒绝 Namespace，列举其根目录
应使用 `ListScope::Path(Path::root())`。`Path` 仍拒绝空字符串。Namespace 不会扩大
配置的文件系统边界，也不能用来打开、查询属性或写入资源。

平面键的 `LiteralPrefix` 相对于所选范围匹配。例如根为 `folder/`、过滤器为 `a`
时匹配 `folder/a` 和 `folder/ab`；根为 `folder` 时还会匹配 `folderish`。
匹配过程不补分隔符，也不规范化键文本。Namespace 的过滤器匹配完整逻辑键。
打开流之前，会按 provider 的路径文本上限检查根与过滤器合并后的长度。

列举 deadline 从目录流构造完成时开始计算，每次调用 provider 前后都会检查。
到期后收到的成功条目或 EOF 会被拒绝；实际 provider 错误保留原类型和错误链。
这是一种协作式预算，不能中断永久 Pending 的 future。只构造再丢弃未经 poll 的
next-entry future，不会改变流状态。

`read_prefix` 只打开一次 reader，不额外 stat，消费字节数不超过前缀上限。
只有 `RangeRead` 为 **Guaranteed**、未请求 checksum、前缀长度为正，且范围可表示
并符合 provider 上限时，才会自动添加或收紧 range；原始选项总是先校验。
Conditional 或不支持范围读取的 provider 仍可顺序读取前缀。BestEffort checksum
保留原请求；Required checksum 会返回 `RequirementNotMet`，因为仅读取前缀不能确认
完整校验。需要该保证时使用完整的 `read_all`。返回和消费上限不等于网络预取量保证。

## ^0.6 的打开失败与恢复协议

同步、异步门面的 `open_writer`、`create_temp_file` 和 `create_temp_directory`
均返回 `OpenFailure<R>`。`Preflight` 在 provider I/O 前失败，不会有恢复 session。
`ProviderOpen` 表示 provider 未返回已打开的 envelope；writer 打开失败不会产生门面恢复 session。
但临时资源的 recoverable SPI 可在创建失败时交回部分创建资源的 cleanup session，门面会将其包装为
`RejectedTempResource` 或 `RejectedAsyncTempResource`。兼容旧 `create_temp_file` 和
`create_temp_directory` 方法的默认桥接只包装错误，不会交回部分创建 session。`OutcomeValidation`
表示 provider 已返回 session，但身份校验失败；错误会持有 `RejectedWriter`、
`RejectedAsyncWriter`、`RejectedTempResource` 或 `RejectedAsyncTempResource`。
这些恢复句柄仅允许显式 abort/cleanup，不提供写入、commit、keep、persist 或原始 session。
应用应保留错误，或用 `take_recovery` 接管 session；库不提供会丢失恢复责任的普通
`FsError` 转换。

清理失败或已轮询的清理 future 被取消后，会话仍保留，清理状态变为
`RecoveryCleanupState::Indeterminate`；丢弃未轮询的 future 不改变状态。
确认清理完成后状态为 `Completed`，再次清理只返回 `InvalidState`，不调用 provider。
任意成功的 abort 都确认清理完成；`Indeterminate` 只表示目标发布状态未知。隔离句柄的 Drop 不启动清理，也不调用
`cancel_on_drop`。清理必须依据 session 实际拥有的资源，不能依据未校验的诊断路径。
公开清理错误只使用已配置的 provider 和已知请求路径；没有 parent 的临时请求不伪造路径。
主失败和清理错误应同时保留。

整文件写入和复制通过 `WriterRecovery` / `AsyncWriterRecovery` 交回资源：
`Opened` 是已验证 writer，`Rejected` 只有清理权限。用 `recovery`、适用时的
`recovery_mut` 及 `take_recovery` 替代旧的 writer 专用访问器。
同步 `WriteAllFailure::state()` 和 `written_bytes()` 保存失败时的事实，包括短写确认
字节数和确切提交状态；abort 或取走会话都不改写历史。`into_parts` 返回错误、状态、
已确认字节数和恢复会话。对于打开阶段的 copy 碰撞，只有 provider 打开失败、明确证明无副作用且没有隔离会话
时，才能把碰撞按 Skip 处理；打开身份违例仍是结果不确定的失败。

Provider 仍负责保留和回收未通过 recoverable SPI 交还给核心的 session 及其资源，包括 provider
内部创建但未交回的资源。

## 读取窗口与分配上限

`ReadOptions::validate()` 在能力检查、前缀优化和 provider I/O 之前拒绝显式
 offset + length 溢出，错误为 `InvalidOptions`；未提供 offset 时按零计算。
零长度请求仍检查或打开资源，不能吞掉不存在、权限等错误。到达或超过 EOF 的窗口为空，
跨越 EOF 时返回可读取的后缀。metadata 描述完整资源，不表示窗口大小，也不承诺快照。

同步、异步 `read_all` 和 `read_prefix` 共用可失败的几何扩容缓冲。metadata 只是提示，
即使长度极大也不会据此预分配整份对象，或在读取前拒绝实际很短的流。分配失败返回
`ResourceLimitExceeded`，并保留
底层分配错误 source。`read_all` 可以多读一个字节确认超限；`read_prefix` 不读取前缀
上限以外的探测字节。这些上限约束返回长度和消费量，不等于进程 RSS 或 provider／网络
预取上限。本地 provider 的范围能力为 Conditional，自动缩小前缀请求仍只对声明
Guaranteed `RangeRead` 的 provider 生效。

## 可选的随机读取会话

`open_random_access_reader` 是独立的可选门面操作，供需要从同一对象的不同位置多次采样的
调用方使用。Provider 通过 `ProviderOperation::OpenRandomAccessReader`（值为 11）声明支持，
该 operation 依赖已有的 `Read`；默认 SPI 方法不执行 I/O，直接返回
`UnsupportedOperation`。本设计不增加全局 capability，也不从 `RangeRead` 推断随机读取能力。

Provider 只打开一次，并返回绑定该对象的 session 及从同一对象取得的身份和 metadata。门面校验
metadata 必须表明资源是普通文件或对象，并包含已知长度；长度为零也有效。目录、符号链接、前缀、
其他资源类型或缺少长度都违反 provider 契约。门面校验 envelope，并缓存长度作为本会话可读取范围上界。
这不是内容快照：原地修改可能被读到，缩短可能造成短读或 EOF，增长部分则超出缓存长度范围。每次读取
使用调用方缓冲区和独立偏移；provider 不能重新解析路径。短读合法。空缓冲区返回 0 但不表示观察到 EOF；请求范围不溢出且偏移达到或超过
打开时长度时，也会在不调用 provider 的情况下返回 0。对于上界内的非空 provider 请求，返回 0 才表示
该请求观察到 EOF。超报计数属于契约违例。读取报错时缓冲区
可能已有部分数据，调用方应丢弃。仅当打开返回 `UnsupportedOperation` 或
`UnsupportedCapability` 时，应用可以退回旧的按路径读取；其他打开错误或读取错误后都不能按路径重开。

异步 session 使用独占的 pinned 借用。丢弃未 poll 的 future 不执行 provider I/O；取消 Pending
future 会结束缓冲区借用，但不保证远端工作已停止。Provider 必须保留已打开对象绑定，允许后续
请求从新偏移继续，并确保取消后没有后台工作继续持有或修改缓冲区。
